//! Concrete messaging platform protocol encoders/decoders (Telegram Bot API,
//! Discord Bot/Webhook, Slack Web/Webhook, and HMAC-SHA256 signed generic
//! Webhooks) plus the injectable `GatewayTransport` trait and OS-native HTTPS
//! adapters (macOS `NSURLSession`, Windows `WinHTTP`).

use crate::adapters::core::{
    CancelToken, HttpMethod, HttpRequest, HttpTransport, TimeoutBudget,
};
use crate::gateways::policy::{Platform, SecretValue, scrub_secrets};
use crate::tools::Cancel;
use hmac::{Hmac, KeyInit, Mac};
use iri_string::types::UriAbsoluteStr;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;
use std::collections::BTreeMap;
use std::fmt;
use std::net::{IpAddr, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
#[cfg(target_os = "macos")]
use std::time::Instant;

/// HTTP verb supported by messaging gateway adapters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum GatewayHttpMethod {
    Get,
    Post,
}

/// Outgoing HTTP request produced by a platform encoder.
/// `Debug` redacts authorization headers and embedded bot/webhook tokens.
#[derive(Clone)]
pub struct GatewayHttpRequest {
    pub method: GatewayHttpMethod,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub body: Option<Vec<u8>>,
    pub timeout_secs: u64,
    pub max_response_bytes: usize,
}

impl GatewayHttpRequest {
    pub fn get(url: impl Into<String>) -> Self {
        Self {
            method: GatewayHttpMethod::Get,
            url: url.into(),
            headers: BTreeMap::new(),
            body: None,
            timeout_secs: 20,
            max_response_bytes: 1024 * 1024,
        }
    }

    pub fn post_json(url: impl Into<String>, payload: &Value) -> Result<Self, GatewayTransportError> {
        let body = serde_json::to_vec(payload).map_err(|e| GatewayTransportError::Protocol {
            message: format!("Failed to encode JSON request: {e}"),
        })?;
        let mut headers = BTreeMap::new();
        headers.insert("Content-Type".into(), "application/json; charset=utf-8".into());
        headers.insert("Accept".into(), "application/json".into());
        Ok(Self {
            method: GatewayHttpMethod::Post,
            url: url.into(),
            headers,
            body: Some(body),
            timeout_secs: 20,
            max_response_bytes: 1024 * 1024,
        })
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name.into(), value.into());
        self
    }

    /// Validate that no header name or value contains CR, LF, or NUL bytes
    /// (preventing HTTP header injection on WinHTTP and NSURLSession).
    pub fn validate_headers(&self) -> Result<(), GatewayTransportError> {
        for (name, value) in &self.headers {
            if name.is_empty()
                || name.bytes().any(|b| {
                    matches!(b, b'\r' | b'\n' | 0 | b':' | b' ' | b'\t') || b < 0x20 || b == 0x7f
                })
            {
                return Err(GatewayTransportError::Protocol {
                    message: "Invalid HTTP header name.".into(),
                });
            }
            if value.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0)) {
                return Err(GatewayTransportError::Protocol {
                    message: "Invalid HTTP header value.".into(),
                });
            }
        }
        Ok(())
    }

    /// URL with any Telegram bot token or webhook token segment scrubbed for logs.
    pub fn redacted_url(&self) -> String {
        redact_url_credentials(&self.url)
    }
}

impl fmt::Debug for GatewayHttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let safe_headers: BTreeMap<&str, &str> = self
            .headers
            .iter()
            .map(|(k, v)| {
                let lower = k.to_ascii_lowercase();
                let masked = if lower.contains("auth")
                    || lower.contains("token")
                    || lower.contains("secret")
                    || lower.contains("signature")
                    || lower.contains("cookie")
                {
                    "[REDACTED]"
                } else {
                    v.as_str()
                };
                (k.as_str(), masked)
            })
            .collect();
        f.debug_struct("GatewayHttpRequest")
            .field("method", &self.method)
            .field("url", &self.redacted_url())
            .field("headers", &safe_headers)
            .field("body_len", &self.body.as_ref().map_or(0, Vec::len))
            .field("timeout_secs", &self.timeout_secs)
            .finish()
    }
}

/// Raw HTTP response returned by a `GatewayTransport`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GatewayHttpResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl GatewayHttpResponse {
    pub fn json_ok(value: &Value) -> Self {
        let mut headers = BTreeMap::new();
        headers.insert("content-type".into(), "application/json".into());
        Self {
            status: 200,
            headers,
            body: serde_json::to_vec(value).expect("valid JSON"),
        }
    }

    pub fn text(status: u16, body: impl Into<String>) -> Self {
        let mut headers = BTreeMap::new();
        headers.insert("content-type".into(), "text/plain".into());
        Self {
            status,
            headers,
            body: body.into().into_bytes(),
        }
    }

    pub fn no_content() -> Self {
        Self {
            status: 204,
            headers: BTreeMap::new(),
            body: Vec::new(),
        }
    }
}

/// Transport and protocol errors (guaranteed free of raw secrets).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GatewayTransportError {
    Cancelled,
    Timeout,
    InvalidEndpoint { reason: String },
    Network { message: String },
    HttpStatus { status: u16, message: String },
    Protocol { message: String },
    SignatureInvalid { reason: String },
    SizeLimitExceeded { limit_bytes: usize },
}

impl fmt::Display for GatewayTransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("Gateway request cancelled."),
            Self::Timeout => f.write_str("Gateway request timed out."),
            Self::InvalidEndpoint { reason } => write!(f, "Invalid gateway endpoint: {reason}"),
            Self::Network { message } => write!(f, "Gateway network error: {message}"),
            Self::HttpStatus { status, message } => {
                write!(f, "Gateway returned HTTP {status}: {message}")
            }
            Self::Protocol { message } => write!(f, "Gateway protocol error: {message}"),
            Self::SignatureInvalid { reason } => {
                write!(f, "Webhook signature verification failed: {reason}")
            }
            Self::SizeLimitExceeded { limit_bytes } => {
                write!(f, "Gateway response exceeded {limit_bytes} bytes.")
            }
        }
    }
}

impl std::error::Error for GatewayTransportError {}

/// Injectable HTTP transport seam for messaging gateways.
/// Production builds use `NativeHttpsTransport`; tests supply deterministic mocks.
pub trait GatewayTransport: Send + Sync {
    fn send(
        &self,
        request: &GatewayHttpRequest,
        cancel: &Cancel,
    ) -> Result<GatewayHttpResponse, GatewayTransportError>;
}

/// Adapter that bridges BurnOS's shared `crate::adapters::core::HttpTransport`
/// into `GatewayTransport`.
pub struct HttpTransportBridge {
    inner: Arc<dyn HttpTransport>,
}

impl HttpTransportBridge {
    pub fn new(inner: Arc<dyn HttpTransport>) -> Self {
        Self { inner }
    }
}

impl GatewayTransport for HttpTransportBridge {
    fn send(
        &self,
        request: &GatewayHttpRequest,
        cancel: &Cancel,
    ) -> Result<GatewayHttpResponse, GatewayTransportError> {
        if cancel.load(Ordering::Acquire) {
            return Err(GatewayTransportError::Cancelled);
        }
        request.validate_headers()?;
        let method = match request.method {
            GatewayHttpMethod::Get => HttpMethod::Get,
            GatewayHttpMethod::Post => HttpMethod::Post,
        };
        let req = HttpRequest {
            method,
            url: request.url.clone(),
            headers: request.headers.clone(),
            body: request.body.clone(),
            allow_redirects: 0,
        };
        let timeout = Duration::from_secs(request.timeout_secs.clamp(1, 60));
        let budget = TimeoutBudget {
            connect_timeout: timeout.min(Duration::from_secs(10)),
            io_timeout: timeout,
            total_timeout: timeout,
            max_response_bytes: request.max_response_bytes,
            max_items: 256,
        };
        let token = CancelToken::standalone();
        if cancel.load(Ordering::Acquire) {
            token.cancel();
        }
        let resp = self
            .inner
            .execute(&req, &budget, &token, None)
            .map_err(|e| GatewayTransportError::Network {
                message: scrub_secrets(&format!("{e:?}"), &[]).0,
            })?;
        Ok(GatewayHttpResponse {
            status: resp.status,
            headers: resp.headers,
            body: resp.body,
        })
    }
}

/// Platform delivery mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatewayMode {
    /// Telegram Bot API (`sendMessage` / `getUpdates`)
    TelegramBot,
    /// Discord Bot API (`/api/v10/channels/{id}/messages`)
    DiscordBot,
    /// Discord Incoming Webhook (URL loaded from secret resolver)
    DiscordWebhook,
    /// Slack Web API (`chat.postMessage` / `conversations.history`)
    SlackWebApi,
    /// Slack Incoming Webhook (URL loaded from secret resolver)
    SlackWebhook,
    /// Generic HTTPS Webhook signed with HMAC-SHA256
    SignedWebhook,
}

impl GatewayMode {
    pub const fn platform(self) -> Platform {
        match self {
            Self::TelegramBot => Platform::Telegram,
            Self::DiscordBot | Self::DiscordWebhook => Platform::Discord,
            Self::SlackWebApi | Self::SlackWebhook => Platform::Slack,
            Self::SignedWebhook => Platform::Webhook,
        }
    }

    pub const fn supports_polling(self) -> bool {
        matches!(self, Self::TelegramBot | Self::DiscordBot | Self::SlackWebApi)
    }
}

/// Decoded outbound send receipt from a platform API.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecodedReceipt {
    pub remote_message_id: Option<String>,
    pub channel: String,
    pub timestamp: Option<u64>,
}

/// Raw inbound message decoded from a platform poll or webhook payload
/// (before allowlist/policy scrubbing).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawInboundMessage {
    pub platform: Platform,
    pub remote_id: String,
    pub sender_id: String,
    pub sender_name: String,
    pub channel_id: String,
    pub channel_name: Option<String>,
    pub text: String,
    pub timestamp: u64,
    pub is_bot: bool,
}

/// Decoded poll batch with an optional next pagination cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedPollBatch {
    pub messages: Vec<RawInboundMessage>,
    pub next_cursor: Option<String>,
}

// ============================================================================
// URL Validation, Host Allowlists, and Credential Redaction
// ============================================================================

/// Parsed and validated destination endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ValidatedEndpoint {
    pub secure: bool,
    pub host: String,
    pub port: u16,
    pub path_and_query: String,
}

/// Redact any Telegram bot token or Discord/Slack webhook token embedded in a URL.
pub fn redact_url_credentials(url: &str) -> String {
    let mut out = scrub_secrets(url, &[]).0;
    if let Some(idx) = out.find("/bot") {
        let tail = &out[idx + 4..];
        if let Some(slash) = tail.find('/') {
            let candidate = &tail[..slash];
            if candidate.contains(':') {
                let mut rebuilt = String::with_capacity(out.len());
                rebuilt.push_str(&out[..idx + 4]);
                rebuilt.push_str("[REDACTED]");
                rebuilt.push_str(&tail[slash..]);
                out = rebuilt;
            }
        }
    }
    out
}

/// Validate a URL against BurnOS's HTTPS and SSRF rules.
pub fn validate_https_url(url: &str, allow_loopback_http: bool) -> Result<(), GatewayTransportError> {
    parse_validated_endpoint(url, allow_loopback_http).map(|_| ())
}

pub(crate) fn parse_validated_endpoint(
    raw: &str,
    allow_loopback_http: bool,
) -> Result<ValidatedEndpoint, GatewayTransportError> {
    if raw.is_empty() || raw.len() > 2048 || raw.chars().any(char::is_control) {
        return Err(GatewayTransportError::InvalidEndpoint {
            reason: "Endpoint URL is empty, oversized, or contains control characters.".into(),
        });
    }
    let uri = UriAbsoluteStr::new(raw).map_err(|_| GatewayTransportError::InvalidEndpoint {
        reason: "Malformed endpoint URI.".into(),
    })?;
    let scheme = uri.scheme_str().to_ascii_lowercase();
    let authority = uri
        .authority_str()
        .ok_or_else(|| GatewayTransportError::InvalidEndpoint {
            reason: "Endpoint URI is missing a host.".into(),
        })?;
    if authority.contains('@') {
        return Err(GatewayTransportError::InvalidEndpoint {
            reason: "Endpoint URI must not carry embedded userinfo.".into(),
        });
    }
    let (host_raw, explicit_port) = split_host_port(authority)?;
    let host = host_raw.to_ascii_lowercase();

    let (secure, port) = if scheme == "https" {
        if let Some(p) = explicit_port
            && p != 443
        {
            return Err(GatewayTransportError::InvalidEndpoint {
                reason: "Only standard HTTPS port 443 is permitted.".into(),
            });
        }
        if !is_public_domain(&host) {
            return Err(GatewayTransportError::InvalidEndpoint {
                reason: format!("Host '{host}' is not a public DNS domain."),
            });
        }
        (true, 443)
    } else if allow_loopback_http && scheme == "http" && host == "127.0.0.1" {
        let p = explicit_port.ok_or_else(|| GatewayTransportError::InvalidEndpoint {
            reason: "Loopback test endpoint requires an explicit port.".into(),
        })?;
        (false, p)
    } else {
        return Err(GatewayTransportError::InvalidEndpoint {
            reason: "Only HTTPS endpoints are permitted.".into(),
        });
    };

    let raw_path = if uri.path_str().is_empty() {
        "/"
    } else {
        uri.path_str()
    };
    if !raw_path.starts_with('/')
        || raw_path.starts_with("//")
        || raw_path.split('/').any(|seg| matches!(seg, "." | ".."))
    {
        return Err(GatewayTransportError::InvalidEndpoint {
            reason: "Endpoint URI path contains traversal or invalid segments.".into(),
        });
    }
    let path_and_query = match uri.query_str() {
        Some(q) => format!("{raw_path}?{q}"),
        None => raw_path.to_owned(),
    };
    Ok(ValidatedEndpoint {
        secure,
        host,
        port,
        path_and_query,
    })
}

fn split_host_port(authority: &str) -> Result<(&str, Option<u16>), GatewayTransportError> {
    if authority.starts_with('[') {
        return Err(GatewayTransportError::InvalidEndpoint {
            reason: "Numeric IPv6 literals are not permitted.".into(),
        });
    }
    if let Some((host, port_str)) = authority.rsplit_once(':') {
        let port = port_str
            .parse::<u16>()
            .map_err(|_| GatewayTransportError::InvalidEndpoint {
                reason: "Invalid port in endpoint URI.".into(),
            })?;
        Ok((host, Some(port)))
    } else {
        Ok((authority, None))
    }
}

fn is_public_domain(host: &str) -> bool {
    if host.is_empty()
        || host.len() > 253
        || !host.contains('.')
        || host.parse::<IpAddr>().is_ok()
    {
        return false;
    }
    let labels_ok = host.split('.').all(|part| {
        (1..=63).contains(&part.len())
            && !part.starts_with('-')
            && !part.ends_with('-')
            && !part.starts_with("xn--")
            && part
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    });
    if !labels_ok {
        return false;
    }
    let tld = host.rsplit('.').next().unwrap_or_default();
    tld.len() >= 2
        && tld.bytes().all(|b| b.is_ascii_lowercase())
        && !matches!(
            tld,
            "localhost"
                | "local"
                | "internal"
                | "lan"
                | "home"
                | "arpa"
                | "onion"
                | "invalid"
                | "test"
        )
}

pub(crate) fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            !v4.is_private()
                && !v4.is_loopback()
                && !v4.is_link_local()
                && !v4.is_documentation()
                && a != 0
                && a < 224
                && !(a == 100 && (64..128).contains(&b))
                && !matches!((a, b, c), (192, 0, 0) | (192, 88, 99) | (198, 18 | 19, _))
        }
        IpAddr::V6(v6) => {
            let [a, b, ..] = v6.segments();
            (0x2000..0x4000).contains(&a)
                && a != 0x2002
                && !(a == 0x2001 && (b <= 0x01ff || b == 0x0db8))
                && !(a == 0x3fff && b <= 0x0fff)
        }
    }
}

fn check_public_dns(host: &str, port: u16) -> Result<(), GatewayTransportError> {
    let mut resolved = (host, port)
        .to_socket_addrs()
        .map_err(|_| GatewayTransportError::Network {
            message: format!("Could not resolve gateway host '{host}'."),
        })?
        .peekable();
    if resolved.peek().is_none() || resolved.any(|addr| !is_public_ip(addr.ip())) {
        return Err(GatewayTransportError::InvalidEndpoint {
            reason: format!("Host '{host}' resolved to a non-public address."),
        });
    }
    Ok(())
}

fn validate_path_segment(value: &str, label: &str) -> Result<(), GatewayTransportError> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_@".contains(&b))
    {
        return Err(GatewayTransportError::Protocol {
            message: format!("Invalid {label} identifier."),
        });
    }
    Ok(())
}

fn url_encode(value: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn hex_decode(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    let bytes = hex.as_bytes();
    for pair in bytes.as_chunks::<2>().0 {
        let s = std::str::from_utf8(pair).ok()?;
        out.push(u8::from_str_radix(s, 16).ok()?);
    }
    Some(out)
}

/// Constant-time comparison for shared-secret tokens (such as Telegram webhook secret headers).
pub fn verify_constant_time_token(expected: &SecretValue, supplied: &str) -> bool {
    let a = expected.as_bytes();
    let b = supplied.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ============================================================================
// HMAC-SHA256 Signing & Verification (Generic Webhook + Slack Events)
// ============================================================================

/// Compute an HMAC-SHA256 signature header (`sha256=<hex>`) over
/// `"{timestamp}.{body}"` using the provided signing secret.
pub fn sign_webhook_payload(
    secret: &SecretValue,
    timestamp_secs: u64,
    body: &[u8],
) -> Result<String, GatewayTransportError> {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).map_err(|_| {
            GatewayTransportError::SignatureInvalid {
                reason: "Unable to initialize HMAC-SHA256 signing key.".into(),
            }
        })?;
    let ts_prefix = format!("{timestamp_secs}.");
    mac.update(ts_prefix.as_bytes());
    mac.update(body);
    let tag = mac.finalize().into_bytes();
    Ok(format!("sha256={}", hex_encode(&tag)))
}

/// Verify an inbound HMAC-SHA256 webhook signature (`sha256=<hex>`) and check
/// timestamp skew against `now_epoch_secs` to prevent replay attacks.
pub fn verify_webhook_signature(
    secret: &SecretValue,
    timestamp_secs: u64,
    body: &[u8],
    signature_header: &str,
    now_epoch_secs: u64,
    max_skew_secs: u64,
) -> Result<(), GatewayTransportError> {
    let skew = now_epoch_secs.abs_diff(timestamp_secs);
    if skew > max_skew_secs {
        return Err(GatewayTransportError::SignatureInvalid {
            reason: format!("Webhook timestamp skew ({skew}s) exceeds limit ({max_skew_secs}s)."),
        });
    }
    let hex_part = signature_header
        .trim()
        .strip_prefix("sha256=")
        .or_else(|| signature_header.trim().strip_prefix("SHA256="))
        .ok_or_else(|| GatewayTransportError::SignatureInvalid {
            reason: "Missing sha256= signature prefix.".into(),
        })?;
    let expected_bytes = hex_decode(hex_part).ok_or_else(|| {
        GatewayTransportError::SignatureInvalid {
            reason: "Malformed hex digest in signature header.".into(),
        }
    })?;
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).map_err(|_| {
            GatewayTransportError::SignatureInvalid {
                reason: "Unable to initialize HMAC-SHA256 key.".into(),
            }
        })?;
    let ts_prefix = format!("{timestamp_secs}.");
    mac.update(ts_prefix.as_bytes());
    mac.update(body);
    mac.verify_slice(&expected_bytes)
        .map_err(|_| GatewayTransportError::SignatureInvalid {
            reason: "HMAC-SHA256 digest mismatch.".into(),
        })
}

/// Compute a Slack Events API v0 signature (`v0=<hex>` over `v0:{timestamp}:{body}`).
pub fn sign_slack_payload(
    signing_secret: &SecretValue,
    timestamp_secs: u64,
    body: &[u8],
) -> Result<String, GatewayTransportError> {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(signing_secret.as_bytes()).map_err(|_| {
            GatewayTransportError::SignatureInvalid {
                reason: "Unable to initialize Slack HMAC-SHA256 key.".into(),
            }
        })?;
    let prefix = format!("v0:{timestamp_secs}:");
    mac.update(prefix.as_bytes());
    mac.update(body);
    Ok(format!("v0={}", hex_encode(&mac.finalize().into_bytes())))
}

/// Verify an inbound Slack Events API v0 signature and replay window.
pub fn verify_slack_signature(
    signing_secret: &SecretValue,
    timestamp_secs: u64,
    body: &[u8],
    signature_header: &str,
    now_epoch_secs: u64,
    max_skew_secs: u64,
) -> Result<(), GatewayTransportError> {
    let skew = now_epoch_secs.abs_diff(timestamp_secs);
    if skew > max_skew_secs {
        return Err(GatewayTransportError::SignatureInvalid {
            reason: format!("Slack request timestamp skew ({skew}s) exceeds limit."),
        });
    }
    let hex_part = signature_header
        .trim()
        .strip_prefix("v0=")
        .ok_or_else(|| GatewayTransportError::SignatureInvalid {
            reason: "Missing v0= Slack signature prefix.".into(),
        })?;
    let expected_bytes = hex_decode(hex_part).ok_or_else(|| {
        GatewayTransportError::SignatureInvalid {
            reason: "Malformed hex digest in Slack signature.".into(),
        }
    })?;
    let mut mac =
        Hmac::<Sha256>::new_from_slice(signing_secret.as_bytes()).map_err(|_| {
            GatewayTransportError::SignatureInvalid {
                reason: "Unable to initialize Slack HMAC-SHA256 key.".into(),
            }
        })?;
    let prefix = format!("v0:{timestamp_secs}:");
    mac.update(prefix.as_bytes());
    mac.update(body);
    mac.verify_slice(&expected_bytes)
        .map_err(|_| GatewayTransportError::SignatureInvalid {
            reason: "Slack v0 HMAC-SHA256 digest mismatch.".into(),
        })
}

// ============================================================================
// Telegram Bot API Codec
// ============================================================================

pub fn encode_telegram_send(
    bot_token: &SecretValue,
    chat_id: &str,
    text: &str,
    reply_to_message_id: Option<i64>,
) -> Result<GatewayHttpRequest, GatewayTransportError> {
    if chat_id.trim().is_empty() || text.trim().is_empty() {
        return Err(GatewayTransportError::Protocol {
            message: "Telegram chat_id and text must be non-empty.".into(),
        });
    }
    let token = bot_token.as_str();
    if token.contains('/') || token.contains('?') || token.contains('#') {
        return Err(GatewayTransportError::Protocol {
            message: "Invalid Telegram bot token format.".into(),
        });
    }
    let url = format!("https://api.telegram.org/bot{token}/sendMessage");
    let clipped = clip_chars(text, 4096);
    let mut payload = json!({
        "chat_id": chat_id.trim(),
        "text": clipped,
        "disable_web_page_preview": true,
    });
    if let Some(reply_id) = reply_to_message_id {
        payload["reply_to_message_id"] = json!(reply_id);
    }
    GatewayHttpRequest::post_json(url, &payload).map(|r| r.with_header("User-Agent", "BurnOS/2"))
}

pub fn decode_telegram_send(
    response: &GatewayHttpResponse,
    target_chat: &str,
) -> Result<DecodedReceipt, GatewayTransportError> {
    let val = parse_json_body(&response.body)?;
    if response.status >= 400 || val["ok"].as_bool() != Some(true) {
        let desc = val["description"]
            .as_str()
            .unwrap_or("Telegram API rejected the message");
        return Err(GatewayTransportError::HttpStatus {
            status: response.status,
            message: scrub_secrets(desc, &[]).0,
        });
    }
    let result = &val["result"];
    let remote_message_id = result["message_id"]
        .as_i64()
        .map(|id| id.to_string())
        .or_else(|| result["message_id"].as_str().map(str::to_owned));
    let channel = result["chat"]["id"]
        .as_i64()
        .map(|id| id.to_string())
        .or_else(|| result["chat"]["id"].as_str().map(str::to_owned))
        .unwrap_or_else(|| target_chat.to_owned());
    let timestamp = result["date"].as_u64();
    Ok(DecodedReceipt {
        remote_message_id,
        channel,
        timestamp,
    })
}

pub fn encode_telegram_poll(
    bot_token: &SecretValue,
    offset: Option<i64>,
    limit: u8,
) -> Result<GatewayHttpRequest, GatewayTransportError> {
    let token = bot_token.as_str();
    if token.contains('/') || token.contains('?') || token.contains('#') {
        return Err(GatewayTransportError::Protocol {
            message: "Invalid Telegram bot token format.".into(),
        });
    }
    let url = format!("https://api.telegram.org/bot{token}/getUpdates");
    let mut payload = json!({
        "limit": limit.clamp(1, 100),
        "timeout": 0,
        "allowed_updates": ["message", "channel_post"],
    });
    if let Some(off) = offset {
        payload["offset"] = json!(off);
    }
    GatewayHttpRequest::post_json(url, &payload).map(|r| r.with_header("User-Agent", "BurnOS/2"))
}

pub fn decode_telegram_poll(
    response: &GatewayHttpResponse,
) -> Result<DecodedPollBatch, GatewayTransportError> {
    let val = parse_json_body(&response.body)?;
    if response.status >= 400 || val["ok"].as_bool() != Some(true) {
        let desc = val["description"]
            .as_str()
            .unwrap_or("Telegram getUpdates failed");
        return Err(GatewayTransportError::HttpStatus {
            status: response.status,
            message: scrub_secrets(desc, &[]).0,
        });
    }
    let updates = val["result"]
        .as_array()
        .ok_or_else(|| GatewayTransportError::Protocol {
            message: "Telegram getUpdates missing result array.".into(),
        })?;
    let mut messages = Vec::new();
    let mut max_update_id: Option<i64> = None;
    for update in updates {
        if let Some(uid) = update["update_id"].as_i64() {
            max_update_id = Some(max_update_id.map_or(uid, |cur| cur.max(uid)));
        }
        if let Some(msg) = parse_telegram_update_value(update) {
            messages.push(msg);
        }
    }
    Ok(DecodedPollBatch {
        messages,
        next_cursor: max_update_id.map(|id| id.saturating_add(1).to_string()),
    })
}

pub fn decode_telegram_webhook(
    body: &[u8],
    headers: &BTreeMap<String, String>,
    expected_secret: Option<&SecretValue>,
) -> Result<RawInboundMessage, GatewayTransportError> {
    if let Some(expected) = expected_secret {
        let supplied = header_ignore_case(headers, "x-telegram-bot-api-secret-token")
            .ok_or_else(|| GatewayTransportError::SignatureInvalid {
                reason: "Missing X-Telegram-Bot-Api-Secret-Token header.".into(),
            })?;
        if !verify_constant_time_token(expected, supplied) {
            return Err(GatewayTransportError::SignatureInvalid {
                reason: "Telegram secret token mismatch.".into(),
            });
        }
    }
    let val = parse_json_body(body)?;
    parse_telegram_update_value(&val).ok_or_else(|| GatewayTransportError::Protocol {
        message: "Telegram webhook update contained no text message.".into(),
    })
}

fn parse_telegram_update_value(update: &Value) -> Option<RawInboundMessage> {
    let msg = update
        .get("message")
        .or_else(|| update.get("channel_post"))?;
    let text = msg
        .get("text")
        .or_else(|| msg.get("caption"))
        .and_then(Value::as_str)?;
    let remote_id = msg["message_id"]
        .as_i64()
        .map(|n| n.to_string())
        .or_else(|| update["update_id"].as_i64().map(|n| format!("upd-{n}")))?;
    let chat = &msg["chat"];
    let channel_id = chat["id"]
        .as_i64()
        .map(|n| n.to_string())
        .or_else(|| chat["id"].as_str().map(str::to_owned))?;
    let channel_name = chat["title"]
        .as_str()
        .or_else(|| chat["username"].as_str())
        .map(str::to_owned);
    let from = &msg["from"];
    let sender_id = from["id"]
        .as_i64()
        .map(|n| n.to_string())
        .or_else(|| from["username"].as_str().map(str::to_owned))
        .unwrap_or_else(|| channel_id.clone());
    let sender_name = from["username"]
        .as_str()
        .or_else(|| from["first_name"].as_str())
        .or(channel_name.as_deref())
        .unwrap_or("unknown")
        .to_owned();
    let is_bot = from["is_bot"].as_bool().unwrap_or(false);
    let timestamp = msg["date"].as_u64().unwrap_or(0);
    Some(RawInboundMessage {
        platform: Platform::Telegram,
        remote_id,
        sender_id,
        sender_name,
        channel_id,
        channel_name,
        text: text.to_owned(),
        timestamp,
        is_bot,
    })
}

// ============================================================================
// Discord Bot API & Incoming Webhook Codec
// ============================================================================

pub fn encode_discord_bot_send(
    bot_token: &SecretValue,
    channel_id: &str,
    text: &str,
) -> Result<GatewayHttpRequest, GatewayTransportError> {
    validate_path_segment(channel_id.trim(), "Discord channel")?;
    if text.trim().is_empty() {
        return Err(GatewayTransportError::Protocol {
            message: "Discord message content cannot be empty.".into(),
        });
    }
    let url = format!(
        "https://discord.com/api/v10/channels/{}/messages",
        channel_id.trim()
    );
    let payload = json!({
        "content": clip_chars(text, 2000),
        "allowed_mentions": { "parse": [] }
    });
    GatewayHttpRequest::post_json(url, &payload).map(|r| {
        r.with_header("Authorization", format!("Bot {}", bot_token.as_str()))
            .with_header("User-Agent", "DiscordBot (https://burnos.ai, 2.0)")
    })
}

pub fn encode_discord_webhook_send(
    webhook_url_secret: &SecretValue,
    text: &str,
    username: Option<&str>,
) -> Result<GatewayHttpRequest, GatewayTransportError> {
    let raw_url = webhook_url_secret.as_str().trim();
    let endpoint = parse_validated_endpoint(raw_url, false)?;
    if !matches!(
        endpoint.host.as_str(),
        "discord.com" | "discordapp.com" | "canary.discord.com" | "ptb.discord.com"
    ) || !endpoint.path_and_query.starts_with("/api/webhooks/")
    {
        return Err(GatewayTransportError::InvalidEndpoint {
            reason: "Discord webhook URL must target discord.com/api/webhooks/.".into(),
        });
    }
    if text.trim().is_empty() {
        return Err(GatewayTransportError::Protocol {
            message: "Discord webhook content cannot be empty.".into(),
        });
    }
    let url = if raw_url.contains('?') {
        raw_url.to_owned()
    } else {
        format!("{raw_url}?wait=true")
    };
    let mut payload = json!({
        "content": clip_chars(text, 2000),
        "allowed_mentions": { "parse": [] }
    });
    if let Some(name) = username.filter(|s| !s.trim().is_empty()) {
        payload["username"] = json!(name.trim());
    }
    GatewayHttpRequest::post_json(url, &payload).map(|r| r.with_header("User-Agent", "BurnOS/2"))
}

pub fn decode_discord_send(
    response: &GatewayHttpResponse,
    target_channel: &str,
) -> Result<DecodedReceipt, GatewayTransportError> {
    if response.status == 204 {
        return Ok(DecodedReceipt {
            remote_message_id: None,
            channel: target_channel.to_owned(),
            timestamp: None,
        });
    }
    if response.status >= 400 {
        let msg = serde_json::from_slice::<Value>(&response.body)
            .ok()
            .and_then(|v| v["message"].as_str().map(str::to_owned))
            .unwrap_or_else(|| "Discord API rejected the message".into());
        return Err(GatewayTransportError::HttpStatus {
            status: response.status,
            message: scrub_secrets(&msg, &[]).0,
        });
    }
    let val = parse_json_body(&response.body)?;
    Ok(DecodedReceipt {
        remote_message_id: val["id"].as_str().map(str::to_owned),
        channel: val["channel_id"]
            .as_str()
            .unwrap_or(target_channel)
            .to_owned(),
        timestamp: None,
    })
}

pub fn encode_discord_poll(
    bot_token: &SecretValue,
    channel_id: &str,
    after_message_id: Option<&str>,
    limit: u8,
) -> Result<GatewayHttpRequest, GatewayTransportError> {
    validate_path_segment(channel_id.trim(), "Discord channel")?;
    let mut url = format!(
        "https://discord.com/api/v10/channels/{}/messages?limit={}",
        channel_id.trim(),
        limit.clamp(1, 100)
    );
    if let Some(after) = after_message_id.filter(|s| !s.trim().is_empty()) {
        validate_path_segment(after.trim(), "Discord message cursor")?;
        url.push_str("&after=");
        url.push_str(after.trim());
    }
    Ok(GatewayHttpRequest::get(url)
        .with_header("Authorization", format!("Bot {}", bot_token.as_str()))
        .with_header("Accept", "application/json")
        .with_header("User-Agent", "DiscordBot (https://burnos.ai, 2.0)"))
}

pub fn decode_discord_poll(
    response: &GatewayHttpResponse,
    channel_id: &str,
    now_epoch_secs: u64,
) -> Result<DecodedPollBatch, GatewayTransportError> {
    if response.status >= 400 {
        let msg = serde_json::from_slice::<Value>(&response.body)
            .ok()
            .and_then(|v| v["message"].as_str().map(str::to_owned))
            .unwrap_or_else(|| "Discord channel history request failed".into());
        return Err(GatewayTransportError::HttpStatus {
            status: response.status,
            message: scrub_secrets(&msg, &[]).0,
        });
    }
    let val = parse_json_body(&response.body)?;
    let arr = val
        .as_array()
        .ok_or_else(|| GatewayTransportError::Protocol {
            message: "Discord messages response must be a JSON array.".into(),
        })?;
    let mut messages = Vec::new();
    let mut newest_id: Option<String> = None;
    for item in arr {
        let Some(id) = item["id"].as_str() else {
            continue;
        };
        let content = item["content"].as_str().unwrap_or("");
        if content.trim().is_empty() {
            continue;
        }
        // Track highest numeric snowflake when available, else first seen (Discord returns newest-first).
        newest_id = match (&newest_id, id.parse::<u64>(), newest_id.as_deref().and_then(|s| s.parse::<u64>().ok())) {
            (None, _, _) => Some(id.to_owned()),
            (Some(_), Ok(curr), Some(prev)) if curr > prev => Some(id.to_owned()),
            (prev, _, _) => prev.clone(),
        };
        let author = &item["author"];
        let sender_id = author["id"].as_str().unwrap_or("unknown").to_owned();
        let sender_name = author["global_name"]
            .as_str()
            .or_else(|| author["username"].as_str())
            .unwrap_or(&sender_id)
            .to_owned();
        let is_bot = author["bot"].as_bool().unwrap_or(false);
        let chan = item["channel_id"]
            .as_str()
            .unwrap_or(channel_id)
            .to_owned();
        messages.push(RawInboundMessage {
            platform: Platform::Discord,
            remote_id: id.to_owned(),
            sender_id,
            sender_name,
            channel_id: chan,
            channel_name: None,
            text: content.to_owned(),
            timestamp: now_epoch_secs,
            is_bot,
        });
    }
    // Discord returns newest-first; reverse so callers process chronologically.
    messages.reverse();
    Ok(DecodedPollBatch {
        messages,
        next_cursor: newest_id,
    })
}

// ============================================================================
// Slack Web API & Incoming Webhook Codec
// ============================================================================

pub fn encode_slack_web_send(
    bot_token: &SecretValue,
    channel: &str,
    text: &str,
    thread_ts: Option<&str>,
) -> Result<GatewayHttpRequest, GatewayTransportError> {
    if channel.trim().is_empty() || text.trim().is_empty() {
        return Err(GatewayTransportError::Protocol {
            message: "Slack channel and text must be non-empty.".into(),
        });
    }
    let mut payload = json!({
        "channel": channel.trim(),
        "text": clip_chars(text, 4000),
    });
    if let Some(ts) = thread_ts.filter(|s| !s.trim().is_empty()) {
        payload["thread_ts"] = json!(ts.trim());
    }
    GatewayHttpRequest::post_json("https://slack.com/api/chat.postMessage", &payload).map(|r| {
        r.with_header("Authorization", format!("Bearer {}", bot_token.as_str()))
            .with_header("User-Agent", "BurnOS/2")
    })
}

pub fn encode_slack_webhook_send(
    webhook_url_secret: &SecretValue,
    text: &str,
    channel: Option<&str>,
) -> Result<GatewayHttpRequest, GatewayTransportError> {
    let raw_url = webhook_url_secret.as_str().trim();
    let endpoint = parse_validated_endpoint(raw_url, false)?;
    if endpoint.host != "hooks.slack.com" || !endpoint.path_and_query.starts_with("/services/") {
        return Err(GatewayTransportError::InvalidEndpoint {
            reason: "Slack webhook URL must target https://hooks.slack.com/services/...".into(),
        });
    }
    if text.trim().is_empty() {
        return Err(GatewayTransportError::Protocol {
            message: "Slack webhook text cannot be empty.".into(),
        });
    }
    let mut payload = json!({
        "text": clip_chars(text, 4000),
    });
    if let Some(ch) = channel.filter(|s| !s.trim().is_empty()) {
        payload["channel"] = json!(ch.trim());
    }
    GatewayHttpRequest::post_json(raw_url, &payload).map(|r| r.with_header("User-Agent", "BurnOS/2"))
}

pub fn decode_slack_send(
    response: &GatewayHttpResponse,
    target_channel: &str,
    webhook_mode: bool,
) -> Result<DecodedReceipt, GatewayTransportError> {
    if response.status >= 400 {
        let body_str = String::from_utf8_lossy(&response.body);
        return Err(GatewayTransportError::HttpStatus {
            status: response.status,
            message: scrub_secrets(body_str.trim(), &[]).0,
        });
    }
    if webhook_mode {
        let body_str = String::from_utf8_lossy(&response.body);
        if body_str.trim().eq_ignore_ascii_case("ok") || response.body.is_empty() {
            return Ok(DecodedReceipt {
                remote_message_id: None,
                channel: target_channel.to_owned(),
                timestamp: None,
            });
        }
    }
    let val = parse_json_body(&response.body)?;
    if val["ok"].as_bool() != Some(true) {
        let err = val["error"].as_str().unwrap_or("Slack API returned ok=false");
        return Err(GatewayTransportError::HttpStatus {
            status: response.status,
            message: scrub_secrets(err, &[]).0,
        });
    }
    let ts = val["ts"].as_str().map(str::to_owned);
    let epoch = ts
        .as_deref()
        .and_then(|s| s.split('.').next())
        .and_then(|s| s.parse::<u64>().ok());
    Ok(DecodedReceipt {
        remote_message_id: ts,
        channel: val["channel"]
            .as_str()
            .unwrap_or(target_channel)
            .to_owned(),
        timestamp: epoch,
    })
}

pub fn encode_slack_poll(
    bot_token: &SecretValue,
    channel: &str,
    oldest_ts: Option<&str>,
    limit: u8,
) -> Result<GatewayHttpRequest, GatewayTransportError> {
    if channel.trim().is_empty() {
        return Err(GatewayTransportError::Protocol {
            message: "Slack channel ID is required for conversations.history.".into(),
        });
    }
    let mut url = format!(
        "https://slack.com/api/conversations.history?channel={}&limit={}",
        url_encode(channel.trim()),
        limit.clamp(1, 100)
    );
    if let Some(oldest) = oldest_ts.filter(|s| !s.trim().is_empty()) {
        url.push_str("&oldest=");
        url.push_str(&url_encode(oldest.trim()));
    }
    Ok(GatewayHttpRequest::get(url)
        .with_header("Authorization", format!("Bearer {}", bot_token.as_str()))
        .with_header("Accept", "application/json")
        .with_header("User-Agent", "BurnOS/2"))
}

pub fn decode_slack_poll(
    response: &GatewayHttpResponse,
    channel: &str,
) -> Result<DecodedPollBatch, GatewayTransportError> {
    if response.status >= 400 {
        return Err(GatewayTransportError::HttpStatus {
            status: response.status,
            message: "Slack conversations.history HTTP error".into(),
        });
    }
    let val = parse_json_body(&response.body)?;
    if val["ok"].as_bool() != Some(true) {
        let err = val["error"].as_str().unwrap_or("Slack history error");
        return Err(GatewayTransportError::HttpStatus {
            status: response.status,
            message: scrub_secrets(err, &[]).0,
        });
    }
    let items = val["messages"]
        .as_array()
        .ok_or_else(|| GatewayTransportError::Protocol {
            message: "Slack response missing messages array.".into(),
        })?;
    let mut messages = Vec::new();
    let mut newest_ts: Option<String> = None;
    for item in items {
        let Some(text) = item["text"].as_str().filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        let Some(ts) = item["ts"].as_str() else {
            continue;
        };
        if newest_ts.as_deref().is_none_or(|cur| ts > cur) {
            newest_ts = Some(ts.to_owned());
        }
        let sender_id = item["user"]
            .as_str()
            .or_else(|| item["bot_id"].as_str())
            .unwrap_or("unknown")
            .to_owned();
        let sender_name = item["username"]
            .as_str()
            .unwrap_or(&sender_id)
            .to_owned();
        let is_bot = item.get("bot_id").is_some()
            || item["subtype"].as_str() == Some("bot_message");
        let epoch = ts
            .split('.')
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        messages.push(RawInboundMessage {
            platform: Platform::Slack,
            remote_id: ts.to_owned(),
            sender_id,
            sender_name,
            channel_id: channel.to_owned(),
            channel_name: None,
            text: text.to_owned(),
            timestamp: epoch,
            is_bot,
        });
    }
    messages.reverse();
    Ok(DecodedPollBatch {
        messages,
        next_cursor: newest_ts,
    })
}

pub fn decode_slack_event_webhook(
    body: &[u8],
    headers: &BTreeMap<String, String>,
    signing_secret: &SecretValue,
    now_epoch_secs: u64,
    max_skew_secs: u64,
) -> Result<RawInboundMessage, GatewayTransportError> {
    let ts_str = header_ignore_case(headers, "x-slack-request-timestamp").ok_or_else(|| {
        GatewayTransportError::SignatureInvalid {
            reason: "Missing X-Slack-Request-Timestamp header.".into(),
        }
    })?;
    let ts = ts_str.trim().parse::<u64>().map_err(|_| {
        GatewayTransportError::SignatureInvalid {
            reason: "Invalid X-Slack-Request-Timestamp header.".into(),
        }
    })?;
    let sig = header_ignore_case(headers, "x-slack-signature").ok_or_else(|| {
        GatewayTransportError::SignatureInvalid {
            reason: "Missing X-Slack-Signature header.".into(),
        }
    })?;
    verify_slack_signature(signing_secret, ts, body, sig, now_epoch_secs, max_skew_secs)?;
    let val = parse_json_body(body)?;
    let event = val
        .get("event")
        .ok_or_else(|| GatewayTransportError::Protocol {
            message: "Slack webhook payload missing event object.".into(),
        })?;
    let text = event["text"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| GatewayTransportError::Protocol {
            message: "Slack event missing text.".into(),
        })?;
    let remote_id = event["ts"]
        .as_str()
        .or_else(|| val["event_id"].as_str())
        .unwrap_or("slack-evt")
        .to_owned();
    let sender_id = event["user"]
        .as_str()
        .or_else(|| event["bot_id"].as_str())
        .unwrap_or("unknown")
        .to_owned();
    let channel_id = event["channel"]
        .as_str()
        .unwrap_or("direct")
        .to_owned();
    let is_bot = event.get("bot_id").is_some();
    let epoch = event["ts"]
        .as_str()
        .and_then(|s| s.split('.').next())
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(ts);
    Ok(RawInboundMessage {
        platform: Platform::Slack,
        remote_id,
        sender_id: sender_id.clone(),
        sender_name: sender_id,
        channel_id,
        channel_name: None,
        text: text.to_owned(),
        timestamp: epoch,
        is_bot,
    })
}

// ============================================================================
// HMAC-SHA256 Signed Generic Webhook Codec
// ============================================================================

pub fn encode_signed_webhook_send(
    endpoint_url: &str,
    signing_secret: &SecretValue,
    account_id: &str,
    target: &str,
    text: &str,
    timestamp_secs: u64,
    allow_loopback_http: bool,
) -> Result<GatewayHttpRequest, GatewayTransportError> {
    parse_validated_endpoint(endpoint_url, allow_loopback_http)?;
    if text.trim().is_empty() {
        return Err(GatewayTransportError::Protocol {
            message: "Webhook message body cannot be empty.".into(),
        });
    }
    let payload = json!({
        "event": "message.send",
        "gateway_id": account_id,
        "target": target.trim(),
        "text": clip_chars(text, 8192),
        "timestamp": timestamp_secs,
    });
    let mut req = GatewayHttpRequest::post_json(endpoint_url, &payload)?;
    let body_bytes = req.body.as_deref().unwrap_or_default();
    let signature = sign_webhook_payload(signing_secret, timestamp_secs, body_bytes)?;
    req = req
        .with_header("X-BurnOS-Timestamp", timestamp_secs.to_string())
        .with_header("X-BurnOS-Signature", signature)
        .with_header("X-BurnOS-Event", "message.send")
        .with_header("User-Agent", "BurnOS/2");
    Ok(req)
}

pub fn decode_signed_webhook_send(
    response: &GatewayHttpResponse,
    target: &str,
    timestamp_secs: u64,
) -> Result<DecodedReceipt, GatewayTransportError> {
    if response.status >= 400 {
        let preview = String::from_utf8_lossy(&response.body);
        return Err(GatewayTransportError::HttpStatus {
            status: response.status,
            message: scrub_secrets(preview.trim(), &[]).0,
        });
    }
    let remote_message_id = serde_json::from_slice::<Value>(&response.body)
        .ok()
        .and_then(|v| {
            v["message_id"]
                .as_str()
                .or_else(|| v["id"].as_str())
                .map(str::to_owned)
        });
    Ok(DecodedReceipt {
        remote_message_id,
        channel: target.to_owned(),
        timestamp: Some(timestamp_secs),
    })
}

pub fn decode_signed_webhook_inbound(
    body: &[u8],
    headers: &BTreeMap<String, String>,
    signing_secret: &SecretValue,
    now_epoch_secs: u64,
    max_skew_secs: u64,
) -> Result<RawInboundMessage, GatewayTransportError> {
    let ts_str = header_ignore_case(headers, "x-burnos-timestamp").ok_or_else(|| {
        GatewayTransportError::SignatureInvalid {
            reason: "Missing X-BurnOS-Timestamp header.".into(),
        }
    })?;
    let ts = ts_str.trim().parse::<u64>().map_err(|_| {
        GatewayTransportError::SignatureInvalid {
            reason: "Invalid X-BurnOS-Timestamp header.".into(),
        }
    })?;
    let sig = header_ignore_case(headers, "x-burnos-signature")
        .or_else(|| header_ignore_case(headers, "x-hub-signature-256"))
        .ok_or_else(|| GatewayTransportError::SignatureInvalid {
            reason: "Missing X-BurnOS-Signature header.".into(),
        })?;
    verify_webhook_signature(signing_secret, ts, body, sig, now_epoch_secs, max_skew_secs)?;
    let val = parse_json_body(body)?;
    let text = val["text"]
        .as_str()
        .or_else(|| val["message"].as_str())
        .or_else(|| val["body"].as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| GatewayTransportError::Protocol {
            message: "Webhook payload missing text/message/body field.".into(),
        })?;
    let sender_id = val["sender"]
        .as_str()
        .or_else(|| val["from"].as_str())
        .or_else(|| val["user"].as_str())
        .unwrap_or("webhook-sender")
        .to_owned();
    let sender_name = val["sender_name"]
        .as_str()
        .unwrap_or(&sender_id)
        .to_owned();
    let channel_id = val["channel"]
        .as_str()
        .or_else(|| val["room"].as_str())
        .or_else(|| val["source"].as_str())
        .unwrap_or("webhook")
        .to_owned();
    let remote_id = val["id"]
        .as_str()
        .or_else(|| val["message_id"].as_str())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("wh-{ts}"));
    let timestamp = val["timestamp"].as_u64().unwrap_or(ts);
    Ok(RawInboundMessage {
        platform: Platform::Webhook,
        remote_id,
        sender_id,
        sender_name,
        channel_id,
        channel_name: val["channel_name"].as_str().map(str::to_owned),
        text: text.to_owned(),
        timestamp,
        is_bot: false,
    })
}

fn parse_json_body(bytes: &[u8]) -> Result<Value, GatewayTransportError> {
    serde_json::from_slice(bytes).map_err(|_| GatewayTransportError::Protocol {
        message: "Gateway response was not valid JSON.".into(),
    })
}

fn header_ignore_case<'a>(headers: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn clip_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let clipped: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{clipped}…")
    } else {
        clipped
    }
}

// ============================================================================
// Live OS-Native HTTPS Transport (macOS NSURLSession / Windows WinHTTP)
// ============================================================================

/// Production HTTPS transport using BurnOS's native OS TLS stack
/// (`NSURLSession` on macOS, `WinHTTP` on Windows) with zero extra crates.
/// Disables redirects, cookies, caches, and credential persistence.
#[derive(Clone, Debug, Default)]
pub struct NativeHttpsTransport {
    #[cfg(test)]
    allow_loopback_http: bool,
}

impl NativeHttpsTransport {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub(crate) fn for_loopback_tests() -> Self {
        Self {
            allow_loopback_http: true,
        }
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
}

impl GatewayTransport for NativeHttpsTransport {
    fn send(
        &self,
        request: &GatewayHttpRequest,
        cancel: &Cancel,
    ) -> Result<GatewayHttpResponse, GatewayTransportError> {
        if cancel.load(Ordering::Acquire) {
            return Err(GatewayTransportError::Cancelled);
        }
        request.validate_headers()?;
        let endpoint = parse_validated_endpoint(&request.url, self.loopback_allowed())?;
        if endpoint.secure {
            check_public_dns(&endpoint.host, endpoint.port)?;
        }
        #[cfg(target_os = "macos")]
        {
            mac_http::execute(&endpoint, request, cancel)
        }
        #[cfg(windows)]
        {
            win_http::execute(&endpoint, request, cancel)
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            let _ = (endpoint, request, cancel);
            Err(GatewayTransportError::Network {
                message: "Native HTTPS transport is supported on macOS and Windows.".into(),
            })
        }
    }
}

#[cfg(target_os = "macos")]
mod mac_http {
    use super::*;
    use block2::DynBlock;
    use objc2::{
        AllocAnyThread, DefinedClass, define_class, msg_send,
        rc::{Retained, autoreleasepool},
        runtime::ProtocolObject,
    };
    use objc2_foundation::{
        NSData, NSError, NSHTTPURLResponse, NSMutableURLRequest, NSObject, NSObjectProtocol,
        NSString, NSURL, NSURLRequest, NSURLRequestCachePolicy, NSURLResponse, NSURLSession,
        NSURLSessionConfiguration, NSURLSessionDataDelegate, NSURLSessionDataTask,
        NSURLSessionDelegate, NSURLSessionResponseDisposition as Disposition, NSURLSessionTask,
        NSURLSessionTaskDelegate,
    };
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize};
    use std::sync::mpsc::{self, Sender};

    enum WireEvent {
        Done(Vec<u8>),
        Failed(GatewayTransportError),
    }

    struct GatewaySink {
        tx: Sender<WireEvent>,
        cancel: Cancel,
        closed: AtomicBool,
        until: Instant,
        max_bytes: usize,
        received: AtomicUsize,
        status: AtomicU16,
        headers: Mutex<BTreeMap<String, String>>,
        buffer: Mutex<Vec<u8>>,
    }

    impl GatewaySink {
        fn active(&self) -> bool {
            !self.cancel.load(Ordering::Acquire)
                && !self.closed.load(Ordering::Acquire)
                && Instant::now() < self.until
        }

        fn fail(&self, err: GatewayTransportError) {
            if !self.closed.swap(true, Ordering::AcqRel) {
                let _ = self.tx.send(WireEvent::Failed(err));
            }
        }

        fn finish(&self) {
            if !self.closed.swap(true, Ordering::AcqRel) {
                let body = self
                    .buffer
                    .lock()
                    .map(|mut b| std::mem::take(&mut *b))
                    .unwrap_or_default();
                let _ = self.tx.send(WireEvent::Done(body));
            }
        }

        fn push_chunk(&self, chunk: &[u8]) -> bool {
            if !self.active() {
                return false;
            }
            if chunk.is_empty() {
                return true;
            }
            let prev = self.received.fetch_add(chunk.len(), Ordering::AcqRel);
            if prev.saturating_add(chunk.len()) > self.max_bytes {
                self.fail(GatewayTransportError::SizeLimitExceeded {
                    limit_bytes: self.max_bytes,
                });
                return false;
            }
            if let Ok(mut buf) = self.buffer.lock() {
                buf.extend_from_slice(chunk);
                true
            } else {
                false
            }
        }
    }

    define_class!(
        // SAFETY: NSObject has no subclass requirements. Only thread-safe
        // channels, mutexes, and atomics are shared with the serial delegate queue.
        #[unsafe(super = NSObject)]
        #[name = "BurnOSGatewayDelegate"]
        #[ivars = GatewaySink]
        struct GatewayDelegate;

        unsafe impl NSObjectProtocol for GatewayDelegate {}
        unsafe impl NSURLSessionDelegate for GatewayDelegate {}
        unsafe impl NSURLSessionTaskDelegate for GatewayDelegate {
            #[unsafe(method(URLSession:task:willPerformHTTPRedirection:newRequest:completionHandler:))]
            fn redirect(
                &self,
                _: &NSURLSession,
                _: &NSURLSessionTask,
                response: &NSHTTPURLResponse,
                _: &NSURLRequest,
                callback: &DynBlock<dyn Fn(*mut NSURLRequest)>,
            ) {
                self.ivars()
                    .status
                    .store(response.statusCode() as u16, Ordering::Release);
                self.ivars().fail(GatewayTransportError::InvalidEndpoint {
                    reason: "Gateway redirected the request; redirects are disabled.".into(),
                });
                callback.call((std::ptr::null_mut(),));
            }

            #[unsafe(method(URLSession:task:didCompleteWithError:))]
            fn completed(
                &self,
                _: &NSURLSession,
                _: &NSURLSessionTask,
                error: Option<&NSError>,
            ) {
                if error.is_some() {
                    self.ivars().fail(GatewayTransportError::Network {
                        message: "Could not complete native HTTPS request.".into(),
                    });
                } else {
                    self.ivars().finish();
                }
            }
        }
        unsafe impl NSURLSessionDataDelegate for GatewayDelegate {
            #[unsafe(method(URLSession:dataTask:didReceiveResponse:completionHandler:))]
            fn response(
                &self,
                _: &NSURLSession,
                _: &NSURLSessionDataTask,
                response: &NSURLResponse,
                callback: &DynBlock<dyn Fn(Disposition)>,
            ) {
                let code = response
                    .downcast_ref::<NSHTTPURLResponse>()
                    .map(|r| r.statusCode() as u16)
                    .unwrap_or(0);
                self.ivars().status.store(code, Ordering::Release);
                if let Some(mime) = response.MIMEType()
                    && let Ok(mut hdrs) = self.ivars().headers.lock()
                {
                    hdrs.insert("content-type".into(), mime.to_string());
                }
                let allow = self.ivars().active() && code != 0 && !(300..=399).contains(&code);
                if !allow && (300..=399).contains(&code) {
                    self.ivars().fail(GatewayTransportError::InvalidEndpoint {
                        reason: "Gateway redirected the request; redirects are disabled.".into(),
                    });
                }
                callback.call((if allow {
                    Disposition::Allow
                } else {
                    Disposition::Cancel
                },));
            }

            #[unsafe(method(URLSession:dataTask:didReceiveData:))]
            fn data(&self, _: &NSURLSession, task: &NSURLSessionDataTask, data: &NSData) {
                // SAFETY: URLSession provides immutable data for the callback duration.
                if !self.ivars().push_chunk(unsafe { data.as_bytes_unchecked() }) {
                    task.cancel();
                }
            }
        }
    );

    struct SessionGuard(Retained<NSURLSession>);
    impl Drop for SessionGuard {
        fn drop(&mut self) {
            autoreleasepool(|_| self.0.invalidateAndCancel());
        }
    }

    pub(super) fn execute(
        endpoint: &ValidatedEndpoint,
        request: &GatewayHttpRequest,
        cancel: &Cancel,
    ) -> Result<GatewayHttpResponse, GatewayTransportError> {
        request.validate_headers()?;
        let timeout_secs = request.timeout_secs.clamp(1, 60);
        let until = Instant::now() + Duration::from_secs(timeout_secs);
        let (tx, rx) = mpsc::channel();
        let sink = GatewaySink {
            tx,
            cancel: cancel.clone(),
            closed: AtomicBool::new(false),
            until,
            max_bytes: request.max_response_bytes.clamp(1024, 4 * 1024 * 1024),
            received: AtomicUsize::new(0),
            status: AtomicU16::new(0),
            headers: Mutex::new(BTreeMap::new()),
            buffer: Mutex::new(Vec::new()),
        };

        let (session_guard, delegate_ref) = autoreleasepool(|_| -> Result<_, GatewayTransportError> {
            let scheme = if endpoint.secure { "https" } else { "http" };
            let url_str = format!(
                "{scheme}://{}:{}{}",
                endpoint.host, endpoint.port, endpoint.path_and_query
            );
            let url = NSURL::URLWithString(&NSString::from_str(&url_str)).ok_or_else(|| {
                GatewayTransportError::InvalidEndpoint {
                    reason: "Unable to construct NSURL for gateway.".into(),
                }
            })?;
            let ns_req = NSMutableURLRequest::requestWithURL(&url);
            ns_req.setHTTPShouldHandleCookies(false);
            ns_req.setCachePolicy(NSURLRequestCachePolicy::ReloadIgnoringLocalCacheData);
            let verb = match request.method {
                GatewayHttpMethod::Get => "GET",
                GatewayHttpMethod::Post => "POST",
            };
            ns_req.setHTTPMethod(&NSString::from_str(verb));
            ns_req.setValue_forHTTPHeaderField(
                Some(&NSString::from_str("no-store")),
                &NSString::from_str("Cache-Control"),
            );
            for (name, value) in &request.headers {
                ns_req.setValue_forHTTPHeaderField(
                    Some(&NSString::from_str(value)),
                    &NSString::from_str(name),
                );
            }
            if let Some(body) = &request.body {
                ns_req.setHTTPBody(Some(&NSData::with_bytes(body)));
            }
            let config = NSURLSessionConfiguration::ephemeralSessionConfiguration();
            config.setHTTPShouldSetCookies(false);
            config.setHTTPCookieStorage(None);
            config.setURLCredentialStorage(None);
            config.setURLCache(None);
            config.setTimeoutIntervalForRequest(timeout_secs as f64);
            config.setTimeoutIntervalForResource(timeout_secs as f64);

            let allocated = GatewayDelegate::alloc().set_ivars(sink);
            // SAFETY: designated NSObject initializer for our allocated delegate subclass.
            let delegate: Retained<GatewayDelegate> = unsafe { msg_send![super(allocated), init] };
            // SAFETY: ephemeral session using our thread-safe delegate on a system serial queue.
            let session = unsafe {
                NSURLSession::sessionWithConfiguration_delegate_delegateQueue(
                    &config,
                    Some(ProtocolObject::from_ref(&*delegate)),
                    None,
                )
            };
            let task = session.dataTaskWithRequest(&ns_req);
            task.resume();
            Ok((SessionGuard(session), delegate))
        })?;

        let _keep_alive = session_guard;
        loop {
            if cancel.load(Ordering::Acquire) {
                return Err(GatewayTransportError::Cancelled);
            }
            if Instant::now() >= until {
                return Err(GatewayTransportError::Timeout);
            }
            match rx.recv_timeout(Duration::from_millis(25)) {
                Ok(WireEvent::Done(body)) => {
                    let status = delegate_ref.ivars().status.load(Ordering::Acquire);
                    let headers = delegate_ref
                        .ivars()
                        .headers
                        .lock()
                        .map(|h| h.clone())
                        .unwrap_or_default();
                    return Ok(GatewayHttpResponse {
                        status,
                        headers,
                        body,
                    });
                }
                Ok(WireEvent::Failed(err)) => return Err(err),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(GatewayTransportError::Network {
                        message: "Gateway HTTP channel disconnected.".into(),
                    });
                }
            }
        }
    }
}

#[cfg(windows)]
mod win_http {
    use super::*;
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Networking::WinHttp::*;

    struct Handle(*mut c_void);
    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: Handle exclusively owns a valid WinHTTP handle.
            unsafe {
                WinHttpCloseHandle(self.0);
            }
        }
    }

    fn wrap(ptr: *mut c_void) -> Result<Handle, GatewayTransportError> {
        if ptr.is_null() {
            Err(GatewayTransportError::Network {
                message: "WinHTTP initialization failed.".into(),
            })
        } else {
            Ok(Handle(ptr))
        }
    }

    fn check(ok: i32) -> Result<(), GatewayTransportError> {
        if ok == 0 {
            Err(GatewayTransportError::Network {
                message: "WinHTTP request failed.".into(),
            })
        } else {
            Ok(())
        }
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    pub(super) fn execute(
        endpoint: &ValidatedEndpoint,
        request: &GatewayHttpRequest,
        cancel: &Cancel,
    ) -> Result<GatewayHttpResponse, GatewayTransportError> {
        request.validate_headers()?;
        let timeout_ms = (request.timeout_secs.clamp(1, 60) as i32) * 1000;
        let max_bytes = request.max_response_bytes.clamp(1024, 4 * 1024 * 1024);
        let agent = wide("BurnOS/2");
        let host = wide(&endpoint.host);
        let resource = wide(&endpoint.path_and_query);
        let verb = wide(match request.method {
            GatewayHttpMethod::Get => "GET",
            GatewayHttpMethod::Post => "POST",
        });
        let flags = if endpoint.secure {
            WINHTTP_FLAG_SECURE
        } else {
            0
        };
        let disable =
            WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_REDIRECTS | WINHTTP_DISABLE_AUTHENTICATION;
        let body = request.body.as_deref().unwrap_or_default();
        let body_len = u32::try_from(body.len()).map_err(|_| {
            GatewayTransportError::SizeLimitExceeded {
                limit_bytes: u32::MAX as usize,
            }
        })?;

        let mut header_buf: Vec<u16> = Vec::new();
        header_buf.extend("Cache-Control: no-store\r\n".encode_utf16());
        for (k, v) in &request.headers {
            header_buf.extend(k.encode_utf16());
            header_buf.extend(": ".encode_utf16());
            header_buf.extend(v.encode_utf16());
            header_buf.extend("\r\n".encode_utf16());
        }

        // SAFETY: synchronous WinHTTP calls with NUL-terminated UTF-16 buffers.
        unsafe {
            let session = wrap(WinHttpOpen(
                agent.as_ptr(),
                if endpoint.secure {
                    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY
                } else {
                    WINHTTP_ACCESS_TYPE_NO_PROXY
                },
                null(),
                null(),
                0,
            ))?;
            check(WinHttpSetTimeouts(
                session.0,
                5000,
                6000,
                timeout_ms,
                timeout_ms,
            ))?;
            let conn = wrap(WinHttpConnect(session.0, host.as_ptr(), endpoint.port, 0))?;
            let req = wrap(WinHttpOpenRequest(
                conn.0,
                verb.as_ptr(),
                resource.as_ptr(),
                null(),
                null(),
                null(),
                flags,
            ))?;
            check(WinHttpSetOption(
                req.0,
                WINHTTP_OPTION_DISABLE_FEATURE,
                (&raw const disable).cast(),
                size_of::<u32>() as u32,
            ))?;
            if cancel.load(Ordering::Acquire) {
                crate::cloud::wipe(&mut header_buf);
                return Err(GatewayTransportError::Cancelled);
            }
            let sent = WinHttpSendRequest(
                req.0,
                header_buf.as_ptr(),
                header_buf.len() as u32,
                if body.is_empty() {
                    null()
                } else {
                    body.as_ptr().cast()
                },
                body_len,
                body_len,
                0,
            );
            crate::cloud::wipe(&mut header_buf);
            check(sent)?;
            if cancel.load(Ordering::Acquire) {
                return Err(GatewayTransportError::Cancelled);
            }
            check(WinHttpReceiveResponse(req.0, null_mut()))?;
            let mut status = 0u32;
            let mut status_size = size_of::<u32>() as u32;
            check(WinHttpQueryHeaders(
                req.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                null(),
                (&raw mut status).cast(),
                &mut status_size,
                null_mut(),
            ))?;
            if (300..=399).contains(&status) {
                return Err(GatewayTransportError::InvalidEndpoint {
                    reason: "Gateway redirected the request; redirects are disabled.".into(),
                });
            }
            let mut headers = BTreeMap::new();
            let mut mime = [0u16; 256];
            let mut mime_len = std::mem::size_of_val(&mime) as u32;
            if WinHttpQueryHeaders(
                req.0,
                WINHTTP_QUERY_CONTENT_TYPE,
                null(),
                mime.as_mut_ptr().cast(),
                &mut mime_len,
                null_mut(),
            ) != 0
            {
                let count = mime.iter().position(|n| *n == 0).unwrap_or(mime.len());
                headers.insert(
                    "content-type".into(),
                    String::from_utf16_lossy(&mime[..count]),
                );
            }
            let mut out = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                if cancel.load(Ordering::Acquire) {
                    return Err(GatewayTransportError::Cancelled);
                }
                let mut read = 0u32;
                check(WinHttpReadData(
                    req.0,
                    chunk.as_mut_ptr().cast(),
                    chunk.len() as u32,
                    &mut read,
                ))?;
                if read == 0 {
                    break;
                }
                if out.len().saturating_add(read as usize) > max_bytes {
                    return Err(GatewayTransportError::SizeLimitExceeded {
                        limit_bytes: max_bytes,
                    });
                }
                out.extend_from_slice(&chunk[..read as usize]);
            }
            Ok(GatewayHttpResponse {
                status: status as u16,
                headers,
                body: out,
            })
        }
    }
}
