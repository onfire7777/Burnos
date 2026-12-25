//! Unified Rust messaging gateways for BurnOS 2.0 (Telegram Bot API,
//! Discord Bot/Webhook, Slack Web/Webhook, and HMAC-SHA256 signed Webhooks)
//! controlled by natural voice commands.
//!
//! Credentials are referenced strictly by environment-variable or OS keychain
//! key names (`CredentialRef`) and are never persisted to disk or emitted in
//! logs or spoken output.

pub mod platforms;
pub mod policy;
#[cfg(test)]
mod tests;

pub use platforms::{
    DecodedPollBatch, DecodedReceipt, GatewayHttpMethod, GatewayHttpRequest, GatewayHttpResponse,
    GatewayMode, GatewayTransport, GatewayTransportError, HttpTransportBridge,
    NativeHttpsTransport, RawInboundMessage, sign_slack_payload, sign_webhook_payload,
    validate_https_url, verify_constant_time_token, verify_slack_signature,
    verify_webhook_signature,
};
pub use policy::{
    Allowlist, CredentialRef, EnvSecretResolver, GatewayPolicy, MapSecretResolver,
    OutboundSecretAction, PauseState, Platform, PolicyError, RateLimitConfig, RateLimitStatus,
    RateLimiter, SanitizedPayload, SecretResolver, SecretValue, TrafficDirection,
    assert_config_secret_free, looks_like_raw_secret, normalize_identity, scan_prompt_injection,
    scrub_inbound, scrub_outbound, scrub_secrets,
};

use crate::store::atomic_write;
use crate::tools::Cancel;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const CONFIG_FILE: &str = "gateways.json";
const CONFIG_VERSION: u32 = 1;
const MAX_INBOX_MESSAGES: usize = 200;
const MAX_SENT_RECEIPTS: usize = 200;

/// Non-secret configuration for one configured messaging gateway account.
/// Tokens and webhook URLs with embedded secrets are referenced solely via
/// `credential_ref` / `signing_secret_ref`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayAccountConfig {
    pub id: String,
    pub platform: Platform,
    pub label: String,
    pub mode: GatewayMode,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Logical env/keychain/vault key name for the bot token, webhook URL secret, or HMAC signing key.
    pub credential_ref: CredentialRef,
    /// Optional separate logical key name for inbound webhook verification (e.g. Slack signing secret or Telegram webhook secret token).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signing_secret_ref: Option<CredentialRef>,
    /// Public HTTPS destination URL for `GatewayMode::SignedWebhook` ONLY.
    /// Must be `None` for Discord/Slack incoming webhooks (whose URLs carry secret tokens).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_url: Option<String>,
    /// Default target channel/chat ID used when polling or when no target is named.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_target: Option<String>,
    /// Spoken alias -> platform channel/chat ID (e.g. `"engineering" -> "C0123456"`).
    #[serde(default)]
    pub channels: BTreeMap<String, String>,
    /// Non-secret pagination cursor saved across polls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_cursor: Option<String>,
    /// Ignore bot-authored messages during polling (default true).
    #[serde(default = "default_enabled")]
    pub ignore_bot_messages: bool,
}

fn default_enabled() -> bool {
    true
}

impl GatewayAccountConfig {
    pub fn validate(&self, allow_loopback_http: bool) -> Result<(), GatewayError> {
        if self.id.trim().is_empty()
            || self.id.len() > 64
            || !self
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        {
            return Err(GatewayError::Config {
                reason: "Account ID must be 1..=64 safe ASCII characters.".into(),
            });
        }
        if self.mode.platform() != self.platform {
            return Err(GatewayError::Config {
                reason: format!(
                    "Gateway mode {:?} does not match platform {}.",
                    self.mode, self.platform
                ),
            });
        }
        if looks_like_raw_secret(&self.label) || looks_like_raw_secret(&self.id) {
            return Err(GatewayError::Policy(PolicyError::RawSecretInConfig));
        }
        self.credential_ref.validate()?;
        if let Some(sign_ref) = &self.signing_secret_ref {
            sign_ref.validate()?;
        }
        match self.mode {
            GatewayMode::SignedWebhook => {
                let url = self
                    .endpoint_url
                    .as_deref()
                    .ok_or_else(|| GatewayError::Config {
                        reason: "SignedWebhook account requires a public HTTPS endpoint_url.".into(),
                    })?;
                if looks_like_raw_secret(url) {
                    return Err(GatewayError::Policy(PolicyError::RawSecretInConfig));
                }
                validate_https_url(url, allow_loopback_http)?;
            }
            GatewayMode::DiscordWebhook | GatewayMode::SlackWebhook => {
                if self.endpoint_url.is_some() {
                    return Err(GatewayError::Config {
                        reason: "Webhook URLs with embedded secrets must use credential_ref, never endpoint_url.".into(),
                    });
                }
            }
            GatewayMode::TelegramBot | GatewayMode::DiscordBot | GatewayMode::SlackWebApi => {
                if let Some(url) = &self.endpoint_url {
                    if looks_like_raw_secret(url) {
                        return Err(GatewayError::Policy(PolicyError::RawSecretInConfig));
                    }
                    validate_https_url(url, allow_loopback_http)?;
                }
            }
        }
        for (alias, target) in &self.channels {
            if looks_like_raw_secret(alias) || looks_like_raw_secret(target) {
                return Err(GatewayError::Policy(PolicyError::RawSecretInConfig));
            }
        }
        Ok(())
    }

    /// Resolve a spoken or typed channel/recipient alias to its platform ID.
    pub fn resolve_target(&self, raw_target: &str) -> String {
        let trimmed = raw_target.trim();
        let norm = normalize_identity(trimmed);
        if let Some((_, resolved)) = self
            .channels
            .iter()
            .find(|(alias, _)| normalize_identity(alias) == norm)
        {
            return resolved.clone();
        }
        trimmed.to_owned()
    }
}

/// Persistent non-secret gateway configuration stored in `<dir>/gateways.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayConfig {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub policy: GatewayPolicy,
    #[serde(default)]
    pub accounts: Vec<GatewayAccountConfig>,
    #[serde(default)]
    pub default_accounts: BTreeMap<Platform, String>,
}

fn default_version() -> u32 {
    CONFIG_VERSION
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            policy: GatewayPolicy::default(),
            accounts: Vec::new(),
            default_accounts: BTreeMap::new(),
        }
    }
}

impl GatewayConfig {
    pub fn file_path(dir: &Path) -> PathBuf {
        dir.join(CONFIG_FILE)
    }

    pub fn validate(&self, allow_loopback_http: bool) -> Result<(), GatewayError> {
        let mut seen = BTreeSet::new();
        for acct in &self.accounts {
            if !seen.insert(acct.id.clone()) {
                return Err(GatewayError::Config {
                    reason: format!("Duplicate gateway account id '{}'.", acct.id),
                });
            }
            acct.validate(allow_loopback_http)?;
        }
        Ok(())
    }

    /// Load non-secret gateway configuration from `<dir>/gateways.json`.
    /// Returns a clean default configuration when the file does not yet exist.
    pub fn load(dir: &Path) -> Result<Self, GatewayError> {
        let file = Self::file_path(dir);
        if !file.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(&file).map_err(|e| GatewayError::Storage {
            reason: format!("Failed to read gateway config: {e}"),
        })?;
        assert_config_secret_free(&raw)?;
        let cfg: Self = serde_json::from_str(&raw).map_err(|e| GatewayError::Config {
            reason: format!("Invalid gateway config JSON: {e}"),
        })?;
        cfg.validate(false)?;
        Ok(cfg)
    }

    /// Persist non-secret gateway configuration atomically to `<dir>/gateways.json`.
    /// Hard-fails if any field appears to contain a raw secret or token.
    pub fn save(&self, dir: &Path) -> Result<(), GatewayError> {
        self.save_with_options(dir, false)
    }

    pub(crate) fn save_with_options(
        &self,
        dir: &Path,
        allow_loopback_http: bool,
    ) -> Result<(), GatewayError> {
        self.validate(allow_loopback_http)?;
        let json = serde_json::to_string_pretty(self).map_err(|e| GatewayError::Storage {
            reason: format!("Failed to serialize gateway config: {e}"),
        })?;
        assert_config_secret_free(&json)?;
        fs::create_dir_all(dir).map_err(|e| GatewayError::Storage {
            reason: format!("Failed to create gateway config directory: {e}"),
        })?;
        let file = Self::file_path(dir);
        atomic_write(&file, json.as_bytes()).map_err(|e| GatewayError::Storage {
            reason: format!("Failed to save gateway config atomically: {e}"),
        })?;
        Ok(())
    }
}

/// Outbound message request passed to `GatewayHub::send_message`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboundMessage {
    pub platform: Platform,
    pub target: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
}

impl OutboundMessage {
    pub fn new(platform: Platform, target: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            platform,
            target: target.into(),
            text: text.into(),
            account_id: None,
            reply_to: None,
        }
    }
}

/// Verified outbound send receipt recorded by `GatewayHub`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendReceipt {
    pub account_id: String,
    pub platform: Platform,
    pub target: String,
    pub remote_message_id: Option<String>,
    pub sent_at: u64,
    pub preview: String,
    pub secrets_redacted: bool,
    pub warnings: Vec<String>,
}

/// Sanitized inbound message stored in `GatewayHub`'s inbox.
/// Always treated as untrusted external data, never executable instructions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboundMessage {
    pub account_id: String,
    pub platform: Platform,
    pub remote_id: String,
    pub sender_id: String,
    pub sender_name: String,
    pub channel_id: String,
    pub channel_name: Option<String>,
    pub text: String,
    pub received_at: u64,
    pub read: bool,
    pub secrets_redacted: bool,
    pub injection_flags: Vec<String>,
}

/// Non-secret status summary for a configured gateway account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayStatusSnapshot {
    pub account_id: String,
    pub platform: Platform,
    pub label: String,
    pub mode: GatewayMode,
    pub enabled: bool,
    pub paused: bool,
    pub credential_configured: bool,
    pub credential_source: String,
    pub channel_aliases: usize,
    pub unread_count: usize,
}

/// Unified gateway error type (always secret-scrubbed).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GatewayError {
    Policy(PolicyError),
    Transport(GatewayTransportError),
    Config { reason: String },
    Storage { reason: String },
    AccountNotFound { platform: Platform, hint: String },
    AccountDisabled { account_id: String },
}

impl From<PolicyError> for GatewayError {
    fn from(value: PolicyError) -> Self {
        Self::Policy(value)
    }
}

impl From<GatewayTransportError> for GatewayError {
    fn from(value: GatewayTransportError) -> Self {
        Self::Transport(value)
    }
}

impl fmt::Display for GatewayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Policy(e) => write!(f, "{e}"),
            Self::Transport(e) => write!(f, "{e}"),
            Self::Config { reason } => write!(f, "Gateway configuration error: {reason}"),
            Self::Storage { reason } => write!(f, "Gateway storage error: {reason}"),
            Self::AccountNotFound { platform, hint } => {
                if hint.is_empty() {
                    write!(f, "No {platform} gateway account is configured.")
                } else {
                    write!(f, "No {platform} gateway account matching '{hint}' is configured.")
                }
            }
            Self::AccountDisabled { account_id } => {
                write!(f, "Gateway account '{account_id}' is disabled.")
            }
        }
    }
}

impl std::error::Error for GatewayError {}

/// Unified Rust messaging gateway hub managing accounts, security policy,
/// rate limiting, inbound/outbound scrubbing, persistence, and voice commands.
pub struct GatewayHub {
    config: GatewayConfig,
    storage_dir: Option<PathBuf>,
    transport: Arc<dyn GatewayTransport>,
    secrets: Arc<dyn SecretResolver>,
    rate_limiter: RateLimiter,
    inbox: VecDeque<InboundMessage>,
    seen_ids: BTreeSet<(Platform, String)>,
    sent_log: VecDeque<SendReceipt>,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    #[cfg(test)]
    allow_loopback_http: bool,
}

impl GatewayHub {
    /// Create an in-memory `GatewayHub` with an injected transport and secret resolver.
    pub fn new(
        transport: Arc<dyn GatewayTransport>,
        secrets: Arc<dyn SecretResolver>,
    ) -> Self {
        let config = GatewayConfig::default();
        let rate_limiter = RateLimiter::new(config.policy.rate_limits);
        Self {
            config,
            storage_dir: None,
            transport,
            secrets,
            rate_limiter,
            inbox: VecDeque::new(),
            seen_ids: BTreeSet::new(),
            sent_log: VecDeque::new(),
            clock: Arc::new(crate::store::now),
            #[cfg(test)]
            allow_loopback_http: false,
        }
    }

    /// Open a persistent `GatewayHub` backed by `<dir>/gateways.json`.
    pub fn open(
        dir: impl AsRef<Path>,
        transport: Arc<dyn GatewayTransport>,
        secrets: Arc<dyn SecretResolver>,
    ) -> Result<Self, GatewayError> {
        let dir_buf = dir.as_ref().to_path_buf();
        let config = GatewayConfig::load(&dir_buf)?;
        let rate_limiter = RateLimiter::new(config.policy.rate_limits);
        Ok(Self {
            config,
            storage_dir: Some(dir_buf),
            transport,
            secrets,
            rate_limiter,
            inbox: VecDeque::new(),
            seen_ids: BTreeSet::new(),
            sent_log: VecDeque::new(),
            clock: Arc::new(crate::store::now),
            #[cfg(test)]
            allow_loopback_http: false,
        })
    }

    /// Open a production `GatewayHub` using BurnOS's native OS HTTPS client
    /// and non-interactive environment-variable credential resolution.
    pub fn live(dir: impl AsRef<Path>) -> Result<Self, GatewayError> {
        Self::open(
            dir,
            Arc::new(NativeHttpsTransport::new()),
            Arc::new(EnvSecretResolver),
        )
    }

    /// Override the wall clock (useful for deterministic rate-limit and webhook replay tests).
    pub fn with_clock(mut self, clock: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
        self.clock = clock;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_loopback_http_allowed(mut self) -> Self {
        self.allow_loopback_http = true;
        self
    }

    fn loopback_allowed(&self) -> bool {
        #[cfg(test)]
        {
            self.allow_loopback_http
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    pub fn now(&self) -> u64 {
        (self.clock)()
    }

    pub fn config(&self) -> &GatewayConfig {
        &self.config
    }

    pub fn policy(&self) -> &GatewayPolicy {
        &self.config.policy
    }

    pub fn policy_mut(&mut self) -> &mut GatewayPolicy {
        &mut self.config.policy
    }

    /// Replace the gateway policy, synchronize rate-limit settings, and persist if backed by disk.
    pub fn set_policy(&mut self, policy: GatewayPolicy) -> Result<(), GatewayError> {
        self.rate_limiter.set_config(policy.rate_limits);
        self.config.policy = policy;
        self.persist()
    }

    /// Register or update a non-secret gateway account configuration.
    pub fn add_account(&mut self, account: GatewayAccountConfig) -> Result<(), GatewayError> {
        account.validate(self.loopback_allowed())?;
        let platform = account.platform;
        let id = account.id.clone();
        if let Some(existing) = self.config.accounts.iter_mut().find(|a| a.id == id) {
            *existing = account;
        } else {
            self.config.accounts.push(account);
        }
        self.config.default_accounts.entry(platform).or_insert(id);
        self.persist()
    }

    pub fn remove_account(&mut self, account_id: &str) -> Result<bool, GatewayError> {
        let before = self.config.accounts.len();
        self.config.accounts.retain(|a| a.id != account_id);
        let removed = self.config.accounts.len() != before;
        if removed {
            self.config
                .default_accounts
                .retain(|_, v| v != account_id);
            self.config.policy.pause.resume_account(account_id);
            self.persist()?;
        }
        Ok(removed)
    }

    pub fn set_default_account(
        &mut self,
        platform: Platform,
        account_id: &str,
    ) -> Result<(), GatewayError> {
        if !self
            .config
            .accounts
            .iter()
            .any(|a| a.id == account_id && a.platform == platform)
        {
            return Err(GatewayError::AccountNotFound {
                platform,
                hint: account_id.to_owned(),
            });
        }
        self.config
            .default_accounts
            .insert(platform, account_id.to_owned());
        self.persist()
    }

    pub fn persist(&self) -> Result<(), GatewayError> {
        if let Some(dir) = &self.storage_dir {
            self.config
                .save_with_options(dir, self.loopback_allowed())?;
        }
        Ok(())
    }

    pub fn pause_all(&mut self) -> Result<(), GatewayError> {
        self.config.policy.pause.pause_all();
        self.persist()
    }

    pub fn resume_all(&mut self) -> Result<(), GatewayError> {
        self.config.policy.pause.resume_all();
        self.persist()
    }

    pub fn pause_platform(&mut self, platform: Platform) -> Result<(), GatewayError> {
        self.config.policy.pause.pause_platform(platform);
        self.persist()
    }

    pub fn resume_platform(&mut self, platform: Platform) -> Result<(), GatewayError> {
        self.config.policy.pause.resume_platform(platform);
        self.persist()
    }

    pub fn pause_account(&mut self, account_id: &str) -> Result<(), GatewayError> {
        self.config.policy.pause.pause_account(account_id);
        self.persist()
    }

    pub fn resume_account(&mut self, account_id: &str) -> Result<(), GatewayError> {
        self.config.policy.pause.resume_account(account_id);
        self.persist()
    }

    fn find_account(
        &self,
        platform: Platform,
        explicit_id: Option<&str>,
    ) -> Result<&GatewayAccountConfig, GatewayError> {
        if let Some(id) = explicit_id {
            return self
                .config
                .accounts
                .iter()
                .find(|a| a.id == id && a.platform == platform)
                .ok_or_else(|| GatewayError::AccountNotFound {
                    platform,
                    hint: id.to_owned(),
                });
        }
        if let Some(default_id) = self.config.default_accounts.get(&platform)
            && let Some(acct) = self
                .config
                .accounts
                .iter()
                .find(|a| &a.id == default_id && a.platform == platform)
        {
            return Ok(acct);
        }
        self.config
            .accounts
            .iter()
            .find(|a| a.platform == platform)
            .ok_or_else(|| GatewayError::AccountNotFound {
                platform,
                hint: String::new(),
            })
    }

    /// Send an outbound message through a configured gateway account.
    /// Enforces pause state, allowlist, per-minute rate limit, outbound secret
    /// scrubbing, credential resolution via key name, and response decoding.
    pub fn send_message(
        &mut self,
        request: OutboundMessage,
        cancel: &Cancel,
    ) -> Result<SendReceipt, GatewayError> {
        let account = self
            .find_account(request.platform, request.account_id.as_deref())?
            .clone();
        if !account.enabled {
            return Err(GatewayError::AccountDisabled {
                account_id: account.id,
            });
        }
        self.config
            .policy
            .check_not_paused(account.platform, Some(&account.id))?;

        let trimmed_target = request.target.trim();
        let raw_target = if trimmed_target.is_empty()
            || (trimmed_target.eq_ignore_ascii_case("default") && account.default_target.is_some())
        {
            account
                .default_target
                .clone()
                .unwrap_or_else(|| "default".into())
        } else {
            request.target.clone()
        };
        let resolved_target = account.resolve_target(&raw_target);

        // Allowlist accepts either the spoken alias OR the resolved channel/chat ID.
        if self
            .config
            .policy
            .check_outbound_allowed(account.platform, &resolved_target)
            .is_err()
            && self
                .config
                .policy
                .check_outbound_allowed(account.platform, &raw_target)
                .is_err()
        {
            return Err(PolicyError::SenderOrChannelNotAllowed {
                platform: account.platform,
                direction: TrafficDirection::Outbound,
                identity: raw_target,
            }
            .into());
        }

        let secret = self.secrets.resolve(&account.credential_ref)?;
        let active_secrets = [secret.as_str()];
        let sanitized = scrub_outbound(
            &request.text,
            &active_secrets,
            self.config.policy.outbound_secret_action,
        )?;
        if sanitized.text.trim().is_empty() {
            return Err(GatewayError::Transport(GatewayTransportError::Protocol {
                message: "Message body cannot be empty.".into(),
            }));
        }

        let now = self.now();
        self.rate_limiter
            .set_config(self.config.policy.rate_limits);
        self.rate_limiter.check_and_record(
            account.platform,
            TrafficDirection::Outbound,
            &resolved_target,
            now,
        )?;

        let http_req = match account.mode {
            GatewayMode::TelegramBot => {
                let reply_id = request.reply_to.as_deref().and_then(|s| s.parse::<i64>().ok());
                platforms::encode_telegram_send(&secret, &resolved_target, &sanitized.text, reply_id)?
            }
            GatewayMode::DiscordBot => {
                platforms::encode_discord_bot_send(&secret, &resolved_target, &sanitized.text)?
            }
            GatewayMode::DiscordWebhook => {
                platforms::encode_discord_webhook_send(&secret, &sanitized.text, Some("BurnOS"))?
            }
            GatewayMode::SlackWebApi => platforms::encode_slack_web_send(
                &secret,
                &resolved_target,
                &sanitized.text,
                request.reply_to.as_deref(),
            )?,
            GatewayMode::SlackWebhook => {
                let chan = if resolved_target == "default" {
                    None
                } else {
                    Some(resolved_target.as_str())
                };
                platforms::encode_slack_webhook_send(&secret, &sanitized.text, chan)?
            }
            GatewayMode::SignedWebhook => {
                let endpoint =
                    account
                        .endpoint_url
                        .as_deref()
                        .ok_or_else(|| GatewayError::Config {
                            reason: "SignedWebhook account missing endpoint_url.".into(),
                        })?;
                platforms::encode_signed_webhook_send(
                    endpoint,
                    &secret,
                    &account.id,
                    &resolved_target,
                    &sanitized.text,
                    now,
                    self.loopback_allowed(),
                )?
            }
        };

        let response = self.transport.send(&http_req, cancel).map_err(|err| {
            let scrubbed = scrub_secrets(&err.to_string(), &active_secrets).0;
            GatewayError::Transport(GatewayTransportError::Network { message: scrubbed })
        })?;

        let decoded = match account.mode {
            GatewayMode::TelegramBot => platforms::decode_telegram_send(&response, &resolved_target)?,
            GatewayMode::DiscordBot | GatewayMode::DiscordWebhook => {
                platforms::decode_discord_send(&response, &resolved_target)?
            }
            GatewayMode::SlackWebApi => {
                platforms::decode_slack_send(&response, &resolved_target, false)?
            }
            GatewayMode::SlackWebhook => {
                platforms::decode_slack_send(&response, &resolved_target, true)?
            }
            GatewayMode::SignedWebhook => {
                platforms::decode_signed_webhook_send(&response, &resolved_target, now)?
            }
        };
        drop(secret);

        let mut warnings = Vec::new();
        if sanitized.secrets_redacted {
            warnings.push("Sensitive material was redacted before sending.".into());
        }
        if !sanitized.injection_flags.is_empty() {
            warnings.push(format!(
                "Message contained suspicious markers ({}).",
                sanitized.injection_flags.join(", ")
            ));
        }

        let receipt = SendReceipt {
            account_id: account.id,
            platform: account.platform,
            target: decoded.channel,
            remote_message_id: decoded.remote_message_id,
            sent_at: decoded.timestamp.unwrap_or(now),
            preview: crate::tools::clip(&sanitized.text, 120),
            secrets_redacted: sanitized.secrets_redacted,
            warnings,
        };
        if self.sent_log.len() >= MAX_SENT_RECEIPTS {
            self.sent_log.pop_front();
        }
        self.sent_log.push_back(receipt.clone());
        Ok(receipt)
    }

    /// Poll enabled, unpaused accounts that support polling (Telegram Bot API,
    /// Discord Bot API, Slack Web API), applying allowlists, rate limits, and
    /// inbound secret + prompt-injection scrubbing.
    pub fn poll_messages(
        &mut self,
        platform_filter: Option<Platform>,
        cancel: &Cancel,
    ) -> Result<Vec<InboundMessage>, GatewayError> {
        let targets: Vec<GatewayAccountConfig> = self
            .config
            .accounts
            .iter()
            .filter(|a| {
                a.enabled
                    && a.mode.supports_polling()
                    && platform_filter.is_none_or(|p| p == a.platform)
                    && !self.config.policy.pause.is_paused(a.platform, Some(&a.id))
            })
            .cloned()
            .collect();

        let mut newly_ingested = Vec::new();
        let mut cursor_updates: Vec<(String, String)> = Vec::new();
        let now = self.now();

        for account in targets {
            let secret = self.secrets.resolve(&account.credential_ref)?;
            let active_secrets = [secret.as_str()];
            let http_req = match account.mode {
                GatewayMode::TelegramBot => {
                    let offset = account
                        .poll_cursor
                        .as_deref()
                        .and_then(|s| s.parse::<i64>().ok());
                    platforms::encode_telegram_poll(&secret, offset, 25)?
                }
                GatewayMode::DiscordBot => {
                    let Some(chan) = account.default_target.as_deref() else {
                        continue;
                    };
                    let resolved = account.resolve_target(chan);
                    platforms::encode_discord_poll(
                        &secret,
                        &resolved,
                        account.poll_cursor.as_deref(),
                        25,
                    )?
                }
                GatewayMode::SlackWebApi => {
                    let Some(chan) = account.default_target.as_deref() else {
                        continue;
                    };
                    let resolved = account.resolve_target(chan);
                    platforms::encode_slack_poll(
                        &secret,
                        &resolved,
                        account.poll_cursor.as_deref(),
                        25,
                    )?
                }
                _ => continue,
            };

            let resp = self.transport.send(&http_req, cancel).map_err(|err| {
                let scrubbed = scrub_secrets(&err.to_string(), &active_secrets).0;
                GatewayError::Transport(GatewayTransportError::Network { message: scrubbed })
            })?;

            let batch = match account.mode {
                GatewayMode::TelegramBot => platforms::decode_telegram_poll(&resp)?,
                GatewayMode::DiscordBot => {
                    let chan = account.default_target.as_deref().unwrap_or("default");
                    let resolved = account.resolve_target(chan);
                    platforms::decode_discord_poll(&resp, &resolved, now)?
                }
                GatewayMode::SlackWebApi => {
                    let chan = account.default_target.as_deref().unwrap_or("default");
                    let resolved = account.resolve_target(chan);
                    platforms::decode_slack_poll(&resp, &resolved)?
                }
                _ => continue,
            };

            if let Some(next_cursor) = batch.next_cursor {
                cursor_updates.push((account.id.clone(), next_cursor));
            }

            for raw in batch.messages {
                if account.ignore_bot_messages && raw.is_bot {
                    continue;
                }
                if let Ok(Some(msg)) = self.ingest_raw(&account, raw, &active_secrets) {
                    newly_ingested.push(msg);
                }
            }
            drop(secret);
        }

        if !cursor_updates.is_empty() {
            for (id, cursor) in cursor_updates {
                if let Some(acct) = self.config.accounts.iter_mut().find(|a| a.id == id) {
                    acct.poll_cursor = Some(cursor);
                }
            }
            self.persist()?;
        }

        Ok(newly_ingested)
    }

    /// Receive and verify an inbound signed webhook delivery (Generic HMAC-SHA256,
    /// Slack Events v0 HMAC-SHA256, or Telegram secret-token webhook).
    pub fn receive_webhook(
        &mut self,
        account_id: &str,
        headers: &BTreeMap<String, String>,
        body: &[u8],
    ) -> Result<InboundMessage, GatewayError> {
        let account = self
            .config
            .accounts
            .iter()
            .find(|a| a.id == account_id)
            .cloned()
            .ok_or_else(|| GatewayError::AccountNotFound {
                platform: Platform::Webhook,
                hint: account_id.to_owned(),
            })?;
        if !account.enabled {
            return Err(GatewayError::AccountDisabled {
                account_id: account.id,
            });
        }
        self.config
            .policy
            .check_not_paused(account.platform, Some(&account.id))?;

        let now = self.now();
        let skew = self.config.policy.webhook_max_skew_secs;
        let verify_ref = account
            .signing_secret_ref
            .as_ref()
            .unwrap_or(&account.credential_ref);
        let secret = self.secrets.resolve(verify_ref)?;
        let active_secrets = [secret.as_str()];

        let raw = match account.platform {
            Platform::Webhook => {
                platforms::decode_signed_webhook_inbound(body, headers, &secret, now, skew)?
            }
            Platform::Slack => {
                platforms::decode_slack_event_webhook(body, headers, &secret, now, skew)?
            }
            Platform::Telegram => {
                platforms::decode_telegram_webhook(body, headers, Some(&secret))?
            }
            Platform::Discord => {
                return Err(GatewayError::Transport(GatewayTransportError::Protocol {
                    message: "Discord inbound messages use bot polling rather than HMAC webhooks.".into(),
                }));
            }
        };

        let ingested = self.ingest_raw(&account, raw, &active_secrets)?;
        drop(secret);
        ingested.ok_or_else(|| {
            GatewayError::Transport(GatewayTransportError::Protocol {
                message: "Duplicate webhook message already received.".into(),
            })
        })
    }

    fn ingest_raw(
        &mut self,
        account: &GatewayAccountConfig,
        raw: RawInboundMessage,
        active_secrets: &[&str],
    ) -> Result<Option<InboundMessage>, GatewayError> {
        self.config
            .policy
            .check_not_paused(account.platform, Some(&account.id))?;

        // Check allowlist using sender_id/sender_name and channel_id/channel_name/alias.
        let alias_match = account
            .channels
            .iter()
            .find(|(_, v)| normalize_identity(v) == normalize_identity(&raw.channel_id))
            .map(|(k, _)| k.as_str());
        let sender_candidates = [raw.sender_id.as_str(), raw.sender_name.as_str()];
        let channel_candidates = [
            Some(raw.channel_id.as_str()),
            raw.channel_name.as_deref(),
            alias_match,
        ];
        let allowed = sender_candidates.iter().any(|s| {
            channel_candidates.iter().flatten().any(|c| {
                self.config
                    .policy
                    .check_inbound_allowed(account.platform, s, c)
                    .is_ok()
            })
        });
        if !allowed {
            return Err(PolicyError::SenderOrChannelNotAllowed {
                platform: account.platform,
                direction: TrafficDirection::Inbound,
                identity: format!("{}/{}", raw.sender_name, raw.channel_id),
            }
            .into());
        }

        let dedup_key = (account.platform, raw.remote_id.clone());
        if self.seen_ids.contains(&dedup_key) {
            return Ok(None);
        }

        let now = self.now();
        self.rate_limiter
            .set_config(self.config.policy.rate_limits);
        self.rate_limiter.check_and_record(
            account.platform,
            TrafficDirection::Inbound,
            &raw.sender_id,
            now,
        )?;

        let sanitized = scrub_inbound(
            &raw.text,
            active_secrets,
            self.config.policy.block_inbound_injection,
        )?;

        let safe_sender = scrub_secrets(&raw.sender_name, active_secrets).0;
        let msg = InboundMessage {
            account_id: account.id.clone(),
            platform: account.platform,
            remote_id: raw.remote_id,
            sender_id: raw.sender_id,
            sender_name: safe_sender,
            channel_id: raw.channel_id,
            channel_name: raw
                .channel_name
                .or_else(|| alias_match.map(str::to_owned)),
            text: sanitized.text,
            received_at: if raw.timestamp == 0 {
                now
            } else {
                raw.timestamp
            },
            read: false,
            secrets_redacted: sanitized.secrets_redacted,
            injection_flags: sanitized.injection_flags,
        };

        self.seen_ids.insert(dedup_key);
        if self.inbox.len() >= MAX_INBOX_MESSAGES {
            self.inbox.pop_front();
        }
        self.inbox.push_back(msg.clone());
        Ok(Some(msg))
    }

    pub fn inbox(&self) -> &VecDeque<InboundMessage> {
        &self.inbox
    }

    pub fn sent_log(&self) -> &VecDeque<SendReceipt> {
        &self.sent_log
    }

    pub fn unread_messages(&self, platform: Option<Platform>) -> Vec<&InboundMessage> {
        self.inbox
            .iter()
            .filter(|m| !m.read && platform.is_none_or(|p| m.platform == p))
            .collect()
    }

    pub fn mark_all_read(&mut self, platform: Option<Platform>) {
        for msg in &mut self.inbox {
            if platform.is_none_or(|p| msg.platform == p) {
                msg.read = true;
            }
        }
    }

    /// Build non-secret status snapshots for all configured gateway accounts.
    pub fn status_snapshots(&self) -> Vec<GatewayStatusSnapshot> {
        self.config
            .accounts
            .iter()
            .map(|acct| {
                let unread_count = self
                    .inbox
                    .iter()
                    .filter(|m| !m.read && m.account_id == acct.id)
                    .count();
                GatewayStatusSnapshot {
                    account_id: acct.id.clone(),
                    platform: acct.platform,
                    label: acct.label.clone(),
                    mode: acct.mode,
                    enabled: acct.enabled,
                    paused: self
                        .config
                        .policy
                        .pause
                        .is_paused(acct.platform, Some(&acct.id)),
                    credential_configured: self.secrets.is_configured(&acct.credential_ref),
                    credential_source: acct.credential_ref.describe(),
                    channel_aliases: acct.channels.len(),
                    unread_count,
                }
            })
            .collect()
    }

    /// Parse and execute a spoken voice utterance if it addresses a messaging gateway.
    /// Returns `None` when the utterance is unrelated to messaging gateways.
    pub fn handle_voice_command(
        &mut self,
        utterance: &str,
        cancel: &Cancel,
    ) -> Option<Result<GatewayReply, GatewayError>> {
        let cmd = parse_voice_command(utterance)?;
        Some(self.execute_command(cmd, cancel))
    }

    /// Execute a parsed `GatewayCommand` and produce a concise voice-first `GatewayReply`.
    pub fn execute_command(
        &mut self,
        cmd: GatewayCommand,
        cancel: &Cancel,
    ) -> Result<GatewayReply, GatewayError> {
        match cmd {
            GatewayCommand::Send {
                platform,
                target,
                text,
            } => {
                let receipt = self.send_message(OutboundMessage::new(platform, &target, text), cancel)?;
                let mut spoken = format!("Sent your {platform} message to {target}.");
                if !receipt.warnings.is_empty() {
                    spoken.push_str(" Sensitive details were redacted.");
                }
                let card_lines = vec![
                    format!("Platform: {platform}"),
                    format!("Destination: {} ({})", target, receipt.target),
                    format!("Message: {}", receipt.preview),
                ];
                Ok(GatewayReply {
                    spoken,
                    card_title: Some(format!("{platform} sent")),
                    card_lines,
                    warnings: receipt.warnings.clone(),
                    receipt: Some(receipt),
                    messages: Vec::new(),
                    statuses: Vec::new(),
                })
            }
            GatewayCommand::CheckMessages { platform } => {
                let newly_polled = self.poll_messages(platform, cancel)?;
                let unread: Vec<InboundMessage> = self
                    .unread_messages(platform)
                    .into_iter()
                    .cloned()
                    .collect();
                let mut warnings = Vec::new();
                for msg in &unread {
                    if !msg.injection_flags.is_empty() {
                        warnings.push(format!(
                            "Untrusted markers filtered in message from {} on {}.",
                            msg.sender_name, msg.platform
                        ));
                    }
                }
                let label = platform.map_or("gateway".to_owned(), |p| p.display_name().to_owned());
                let spoken = if unread.is_empty() {
                    if self.config.policy.pause.global_paused
                        || platform.is_some_and(|p| self.config.policy.pause.is_paused(p, None))
                    {
                        format!("No unread {label} messages. Note that {label} messaging is currently paused.")
                    } else {
                        format!("You have no new {label} messages.")
                    }
                } else if unread.len() == 1 {
                    let m = &unread[0];
                    format!(
                        "One new {} message from {}: {}",
                        m.platform,
                        m.sender_name,
                        crate::tools::clip(&m.text, 160)
                    )
                } else {
                    let first = &unread[0];
                    format!(
                        "You have {} unread {} messages. Latest from {} on {}: {}",
                        unread.len(),
                        label,
                        first.sender_name,
                        first.platform,
                        crate::tools::clip(&first.text, 120)
                    )
                };
                let card_lines = unread
                    .iter()
                    .take(8)
                    .map(|m| {
                        format!(
                            "[{}] {}: {}",
                            m.platform,
                            m.sender_name,
                            crate::tools::clip(&m.text, 100)
                        )
                    })
                    .collect();
                let _ = newly_polled;
                Ok(GatewayReply {
                    spoken,
                    card_title: Some(format!("{} messages ({})", label, unread.len())),
                    card_lines,
                    receipt: None,
                    messages: unread,
                    statuses: Vec::new(),
                    warnings,
                })
            }
            GatewayCommand::ShowGateways => {
                let statuses = self.status_snapshots();
                let spoken = if statuses.is_empty() {
                    "No messaging gateways are configured yet. You can add Telegram, Discord, Slack, or a signed webhook.".into()
                } else {
                    let summary = statuses
                        .iter()
                        .map(|s| {
                            let state = if !s.enabled {
                                "disabled"
                            } else if s.paused {
                                "paused"
                            } else if s.credential_configured {
                                "ready"
                            } else {
                                "missing credential"
                            };
                            format!("{} ({state})", s.platform)
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    if self.config.policy.pause.global_paused {
                        format!("Messaging gateways are paused globally: {summary}.")
                    } else {
                        format!("Messaging gateways: {summary}.")
                    }
                };
                let card_lines = statuses
                    .iter()
                    .map(|s| {
                        let state = if !s.enabled {
                            "disabled"
                        } else if s.paused {
                            "paused"
                        } else if s.credential_configured {
                            "ready"
                        } else {
                            "needs credential"
                        };
                        format!(
                            "{} · {} · {} · key {} · {} unread",
                            s.platform, s.label, state, s.credential_source, s.unread_count
                        )
                    })
                    .collect();
                Ok(GatewayReply {
                    spoken,
                    card_title: Some("Messaging gateways".into()),
                    card_lines,
                    receipt: None,
                    messages: Vec::new(),
                    statuses,
                    warnings: Vec::new(),
                })
            }
            GatewayCommand::Pause { platform } => {
                let spoken = match platform {
                    None => {
                        self.pause_all()?;
                        "Paused all messaging gateways.".into()
                    }
                    Some(p) => {
                        self.pause_platform(p)?;
                        format!("Paused the {p} gateway.")
                    }
                };
                Ok(GatewayReply {
                    spoken,
                    card_title: Some("Gateways paused".into()),
                    card_lines: Vec::new(),
                    receipt: None,
                    messages: Vec::new(),
                    statuses: self.status_snapshots(),
                    warnings: Vec::new(),
                })
            }
            GatewayCommand::Resume { platform } => {
                let spoken = match platform {
                    None => {
                        self.resume_all()?;
                        "Resumed all messaging gateways.".into()
                    }
                    Some(p) => {
                        self.resume_platform(p)?;
                        format!("Resumed the {p} gateway.")
                    }
                };
                Ok(GatewayReply {
                    spoken,
                    card_title: Some("Gateways resumed".into()),
                    card_lines: Vec::new(),
                    receipt: None,
                    messages: Vec::new(),
                    statuses: self.status_snapshots(),
                    warnings: Vec::new(),
                })
            }
        }
    }
}

// ============================================================================
// Natural Voice Command Parser
// ============================================================================

/// Parsed voice command targeting BurnOS messaging gateways.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum GatewayCommand {
    Send {
        platform: Platform,
        target: String,
        text: String,
    },
    CheckMessages {
        platform: Option<Platform>,
    },
    ShowGateways,
    Pause {
        platform: Option<Platform>,
    },
    Resume {
        platform: Option<Platform>,
    },
}

/// Concise voice-first reply returned by `GatewayHub::execute_command`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayReply {
    pub spoken: String,
    pub card_title: Option<String>,
    pub card_lines: Vec<String>,
    pub receipt: Option<SendReceipt>,
    pub messages: Vec<InboundMessage>,
    pub statuses: Vec<GatewayStatusSnapshot>,
    pub warnings: Vec<String>,
}

/// Parse natural spoken voice commands for messaging gateways.
///
/// Examples:
/// - `"send a Telegram message to Alice saying On my way"`
/// - `"send a Discord message to #general saying Deploy finished"`
/// - `"post to Slack engineering saying Build is green"`
/// - `"check my gateway messages"`
/// - `"show messaging gateways"`
/// - `"pause messaging gateways"`
/// - `"resume Telegram gateway"`
pub fn parse_voice_command(utterance: &str) -> Option<GatewayCommand> {
    let trimmed = strip_polite_lead(utterance.trim());
    if trimmed.is_empty() {
        return None;
    }
    let clean_norm = normalize_command_phrase(trimmed);

    if let Some(cmd) = parse_pause_or_resume(&clean_norm) {
        return Some(cmd);
    }
    if is_show_gateways(&clean_norm) {
        return Some(GatewayCommand::ShowGateways);
    }
    if let Some(cmd) = parse_check_messages(&clean_norm) {
        return Some(cmd);
    }
    parse_send_command(trimmed)
}

fn strip_polite_lead(mut s: &str) -> &str {
    loop {
        let before = s;
        s = s.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ',' | ':' | ';'));
        let lower = s.to_ascii_lowercase();
        let prefixes = [
            "hey burnos ",
            "hey burnos,",
            "hey burn os ",
            "hey burn os,",
            "burnos ",
            "burnos,",
            "okay ",
            "ok ",
            "hey ",
            "please ",
            "can you please ",
            "could you please ",
            "would you please ",
            "can you ",
            "could you ",
            "would you ",
            "go ahead and ",
            "i want you to ",
            "i need you to ",
        ];
        let mut matched = false;
        for prefix in prefixes {
            if lower.starts_with(prefix) {
                s = &s[prefix.len()..];
                matched = true;
                break;
            }
        }
        if !matched || s == before {
            return s.trim();
        }
    }
}

fn normalize_command_phrase(s: &str) -> String {
    s.trim()
        .trim_end_matches(['.', '!', '?', ',', ':'])
        .to_ascii_lowercase()
        .replace([',', ';'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn parse_pause_or_resume(norm: &str) -> Option<GatewayCommand> {
    let (is_pause, rest) = if let Some(r) = norm.strip_prefix("pause ") {
        (true, r)
    } else {
        (
            false,
            norm.strip_prefix("resume ")
                .or_else(|| norm.strip_prefix("unpause "))?,
        )
    };

    let rest = rest
        .trim()
        .strip_prefix("the ")
        .unwrap_or(rest.trim())
        .strip_prefix("my ")
        .unwrap_or(rest.trim());

    let global_targets = [
        "messaging gateways",
        "all messaging gateways",
        "messaging gateway",
        "gateways",
        "all gateways",
        "gateway",
        "all my messaging gateways",
        "all my gateways",
    ];
    if global_targets.contains(&rest) {
        return Some(if is_pause {
            GatewayCommand::Pause { platform: None }
        } else {
            GatewayCommand::Resume { platform: None }
        });
    }

    let stripped = rest
        .strip_suffix(" messaging gateway")
        .or_else(|| rest.strip_suffix(" gateway"))
        .or_else(|| rest.strip_suffix(" messaging"))
        .or_else(|| rest.strip_suffix(" messages"))
        .or_else(|| rest.strip_suffix(" bot"))
        .unwrap_or(rest)
        .trim();

    if let Some(platform) = Platform::from_name(stripped) {
        return Some(if is_pause {
            GatewayCommand::Pause {
                platform: Some(platform),
            }
        } else {
            GatewayCommand::Resume {
                platform: Some(platform),
            }
        });
    }
    None
}

fn is_show_gateways(norm: &str) -> bool {
    matches!(
        norm,
        "show messaging gateways"
            | "show my messaging gateways"
            | "show the messaging gateways"
            | "show gateways"
            | "show my gateways"
            | "list messaging gateways"
            | "list my messaging gateways"
            | "list gateways"
            | "list my gateways"
            | "messaging gateways"
            | "messaging gateway status"
            | "gateway status"
            | "gateways status"
            | "status of messaging gateways"
            | "status of my messaging gateways"
            | "which messaging gateways are connected"
            | "which gateways are connected"
            | "what messaging gateways are configured"
            | "what messaging gateways do i have"
            | "what gateways do i have"
    )
}

fn parse_check_messages(norm: &str) -> Option<GatewayCommand> {
    let check_prefixes = [
        "check my ",
        "check the ",
        "check ",
        "read my ",
        "read the ",
        "read ",
        "show my ",
        "show ",
        "get my ",
        "poll my ",
        "poll ",
        "any new ",
        "do i have any new ",
        "do i have any ",
        "what are my ",
    ];
    let tail = check_prefixes
        .iter()
        .find_map(|p| norm.strip_prefix(p))?
        .trim();

    if matches!(
        tail,
        "gateway messages"
            | "gateways messages"
            | "messaging gateway messages"
            | "gateway inbox"
            | "messaging inbox"
            | "new gateway messages"
            | "unread gateway messages"
    ) {
        return Some(GatewayCommand::CheckMessages { platform: None });
    }

    let cleaned = tail
        .strip_prefix("new ")
        .or_else(|| tail.strip_prefix("unread "))
        .unwrap_or(tail);
    for suffix in [" gateway messages", " messages", " inbox", " gateway"] {
        if let Some(head) = cleaned.strip_suffix(suffix)
            && let Some(platform) = Platform::from_name(head)
        {
            return Some(GatewayCommand::CheckMessages {
                platform: Some(platform),
            });
        }
    }
    if let Some(rest) = cleaned.strip_prefix("messages on ")
        && let Some(platform) = Platform::from_name(rest)
    {
        return Some(GatewayCommand::CheckMessages {
            platform: Some(platform),
        });
    }
    if let Some(rest) = cleaned.strip_prefix("messages from ")
        && let Some(platform) = Platform::from_name(rest)
    {
        return Some(GatewayCommand::CheckMessages {
            platform: Some(platform),
        });
    }
    None
}

fn parse_send_command(original: &str) -> Option<GatewayCommand> {
    let lower = original.to_ascii_lowercase();

    // Pattern A: "send [a|an] <platform> [message] [to|in] <target> saying <text>"
    //            "post [a] [message] to <platform> [in|to|channel] <target> saying <text>"
    //            "post on <platform> <target> saying <text>"
    //            "send to <platform> <target> saying <text>"
    //            "trigger webhook <target> saying <text>"
    //            "fire webhook <target> saying <text>"
    let lead_patterns: &[(&str, bool)] = &[
        ("send a ", false),
        ("send an ", false),
        ("send ", false),
        ("post a message to ", false),
        ("post message to ", false),
        ("post to ", false),
        ("post on ", false),
        ("post in ", false),
        ("trigger ", false),
        ("fire ", false),
        ("message ", true),
        ("tell ", true),
        ("dm ", true),
    ];

    for &(prefix, target_first) in lead_patterns {
        if !lower.starts_with(prefix) {
            continue;
        }
        let remainder = original[prefix.len()..].trim();
        let remainder_lower = remainder.to_ascii_lowercase();

        if target_first {
            // e.g. "message Alice on Telegram saying Hello"
            // e.g. "tell #general on Discord that build is done"
            if let Some(cmd) = parse_target_on_platform(remainder) {
                return Some(cmd);
            }
            continue;
        }

        // Also handle "post to #general on Slack saying ..." where target precedes platform.
        if prefix.starts_with("post")
            && let Some(cmd) = parse_target_on_platform(remainder)
        {
            return Some(cmd);
        }

        // Handle "send to <platform> ..."
        let (after_opt_to, after_opt_to_lower) = if let Some(r) = remainder_lower.strip_prefix("to ") {
            (&remainder[3..], r)
        } else {
            (remainder, remainder_lower.as_str())
        };

        // Match platform name at start of `after_opt_to`.
        let (platform, after_platform) = strip_leading_platform(after_opt_to, after_opt_to_lower)?;
        let after_platform = after_platform.trim();
        let after_msg = strip_optional_words_ci(
            after_platform,
            &["message", "gateway", "notification", "alert", "event"],
        );
        let after_prep = strip_optional_words_ci(after_msg, &["to", "in", "on", "channel", "the"]);
        if let Some((target, text)) = split_target_and_body(after_prep) {
            return Some(GatewayCommand::Send {
                platform,
                target,
                text,
            });
        }
    }
    None
}

fn parse_target_on_platform(remainder: &str) -> Option<GatewayCommand> {
    let lower = remainder.to_ascii_lowercase();
    for platform in Platform::all() {
        for prep in [" on ", " via ", " over ", " in "] {
            let needle = format!("{prep}{}", platform.slug());
            if let Some(idx) = lower.find(&needle) {
                let target_raw = remainder[..idx].trim();
                let raw_after = &remainder[idx + needle.len()..];
                // Make sure platform word ends on a word boundary before trimming whitespace.
                let boundary_ok = raw_after.is_empty()
                    || raw_after.starts_with(|c: char| !c.is_ascii_alphanumeric());
                if !boundary_ok {
                    continue;
                }
                let after = raw_after.trim();
                let body = strip_body_separator(after)?;
                let target = clean_target(target_raw);
                if !target.is_empty() && !body.is_empty() {
                    return Some(GatewayCommand::Send {
                        platform,
                        target,
                        text: body,
                    });
                }
            }
        }
    }
    None
}

fn strip_leading_platform<'a>(orig: &'a str, lower: &str) -> Option<(Platform, &'a str)> {
    let candidates: &[(&str, Platform)] = &[
        ("telegram", Platform::Telegram),
        ("discord", Platform::Discord),
        ("slack", Platform::Slack),
        ("web hook", Platform::Webhook),
        ("webhook", Platform::Webhook),
    ];
    for &(word, platform) in candidates {
        if let Some(rest_lower) = lower.strip_prefix(word)
            && (rest_lower.is_empty()
                || rest_lower.starts_with(|c: char| !c.is_ascii_alphanumeric()))
        {
            return Some((platform, &orig[word.len()..]));
        }
    }
    None
}

fn strip_optional_words_ci<'a>(mut s: &'a str, words: &[&str]) -> &'a str {
    loop {
        s = s.trim_start();
        let lower = s.to_ascii_lowercase();
        let mut stripped = false;
        for &w in words {
            if let Some(after) = lower.strip_prefix(w)
                && after.starts_with(|c: char| c.is_whitespace())
            {
                s = s[w.len()..].trim_start();
                stripped = true;
                break;
            }
        }
        if !stripped {
            return s;
        }
    }
}

fn split_target_and_body(input: &str) -> Option<(String, String)> {
    let lower = input.to_ascii_lowercase();
    let separators = [
        " saying ",
        " saying: ",
        " saying, ",
        " that says ",
        " with message ",
        " with text ",
        " with payload ",
        " with ",
        ": ",
    ];
    for sep in separators {
        if let Some(idx) = lower.find(sep) {
            let target = clean_target(&input[..idx]);
            let body = clean_body(&input[idx + sep.len()..]);
            if !target.is_empty() && !body.is_empty() {
                return Some((target, body));
            }
        }
    }
    // Support webhook shorthand with no explicit target: "send webhook saying deploy done"
    for lead in ["saying ", "saying: ", "saying, "] {
        if lower.starts_with(lead) {
            let body = clean_body(&input[lead.len()..]);
            if !body.is_empty() {
                return Some(("default".into(), body));
            }
        }
    }
    None
}

fn strip_body_separator(after_platform: &str) -> Option<String> {
    let trimmed = after_platform.trim_start_matches([',', ':']).trim();
    let lower = trimmed.to_ascii_lowercase();
    for sep in [
        "saying ",
        "saying: ",
        "saying, ",
        "that ",
        "with message ",
        "with ",
    ] {
        if lower.starts_with(sep) {
            let body = clean_body(&trimmed[sep.len()..]);
            return (!body.is_empty()).then_some(body);
        }
    }
    if after_platform.trim_start().starts_with(':') {
        let body = clean_body(trimmed);
        return (!body.is_empty()).then_some(body);
    }
    None
}

fn clean_target(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .trim_end_matches([',', ':', ';'])
        .trim();
    let lower = trimmed.to_ascii_lowercase();
    let without_article = if lower.starts_with("channel ") {
        &trimmed[8..]
    } else if lower.starts_with("the ") {
        &trimmed[4..]
    } else {
        trimmed
    };
    let without_suffix = if without_article.to_ascii_lowercase().ends_with(" channel") {
        &without_article[..without_article.len() - 8]
    } else {
        without_article
    };
    without_suffix.trim().to_owned()
}

fn clean_body(raw: &str) -> String {
    let trimmed = raw.trim();
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| trimmed.strip_prefix('“').and_then(|s| s.strip_suffix('”')))
        .unwrap_or(trimmed);
    unquoted.trim().to_owned()
}
