//! Explicit failure classification, cross-platform transport normalization, and
//! privacy-safe voice diagnostics for BurnOS 2.0 model providers.
//!
//! Normalizes macOS (`NSURLSession`) and Windows (`WinHTTP`) transport faults,
//! HTTP status codes, `Retry-After` hints, and raw provider errors into canonical
//! [`ProviderError`] values with zero credential or internal-detail leakage.

use crate::continuity::privacy::{PrivacyGuard, strip_ansi_basic};
use crate::continuity::types::{PlatformProfile, ProviderError, ProviderErrorKind, ProviderId};

/// Maximum byte length allowed for a concise voice-first diagnostic summary.
pub const MAX_VOICE_DIAGNOSTIC_CHARS: usize = 200;

/// Maximum millisecond cap applied when parsing untrusted `Retry-After` headers.
pub const MAX_PARSED_RETRY_AFTER_MS: u64 = 600_000;

/// Normalized macOS `NSURLSession` transport error families (`Burnos/src/cloud/mac.rs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MacOsTransportError {
    /// `NSURLErrorTimedOut` (-1001).
    TimedOut,
    /// `NSURLErrorCancelled` (-999).
    Cancelled,
    /// `NSURLErrorCannotFindHost` (-1003) or DNS resolution failure.
    CannotFindHost,
    /// `NSURLErrorCannotConnectToHost` (-1004) or `NSURLErrorNotConnectedToInternet` (-1009).
    CannotConnectToHost,
    /// `NSURLErrorNetworkConnectionLost` (-1005).
    NetworkConnectionLost,
    /// `NSURLErrorSecureConnectionFailed` (-1200) or certificate verification failure (-1202).
    SecureConnectionFailed,
    /// HTTP redirect blocked by `willPerformHTTPRedirection`.
    RedirectAttempted,
}

/// Normalized Windows `WinHTTP` transport error families (`Burnos/src/cloud/windows.rs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WindowsTransportError {
    /// `ERROR_WINHTTP_TIMEOUT` (12002).
    Timeout,
    /// `ERROR_WINHTTP_OPERATION_CANCELLED` (12017).
    OperationCancelled,
    /// `ERROR_WINHTTP_NAME_NOT_RESOLVED` (12007).
    NameNotResolved,
    /// `ERROR_WINHTTP_CANNOT_CONNECT` (12029) or `ERROR_WINHTTP_CONNECTION_ERROR` (12030).
    CannotConnect,
    /// `ERROR_WINHTTP_AUTO_PROXY_SERVICE_ERROR` (12178) or proxy unreachable.
    ProxyUnavailable,
    /// `ERROR_WINHTTP_SECURE_FAILURE` (12175).
    SecureFailure,
    /// `ERROR_WINHTTP_REDIRECT_FAILED` (12156) with `WINHTTP_DISABLE_REDIRECTS`.
    RedirectFailed,
}

/// Platform-native OS transport fault mapped to a platform-neutral [`ProviderError`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PlatformTransportError {
    /// Fault reported by macOS `NSURLSession`.
    MacOs(MacOsTransportError),
    /// Fault reported by Windows `WinHTTP`.
    Windows(WindowsTransportError),
}

impl PlatformTransportError {
    /// Platform profile that originated this transport fault.
    pub const fn platform(self) -> PlatformProfile {
        match self {
            Self::MacOs(_) => PlatformProfile::MacOs,
            Self::Windows(_) => PlatformProfile::Windows,
        }
    }
}

/// Returns `true` when an error kind reflects provider infrastructure unhealthiness
/// that should count toward tripping the per-provider circuit breaker.
pub const fn counts_toward_circuit(kind: ProviderErrorKind) -> bool {
    matches!(
        kind,
        ProviderErrorKind::TransientRateLimit { .. }
            | ProviderErrorKind::TransientTimeout
            | ProviderErrorKind::HardOutage
            | ProviderErrorKind::MalformedStream
    )
}

/// Returns `true` when an error kind permits trying an explicitly approved fallback route.
///
/// `PrivacyBlocked` and `Cancelled` ALWAYS fail closed and NEVER trigger fallback.
pub const fn permits_explicit_fallback(kind: ProviderErrorKind) -> bool {
    !matches!(
        kind,
        ProviderErrorKind::PrivacyBlocked
            | ProviderErrorKind::Cancelled
            | ProviderErrorKind::Unimplemented
    )
}

/// Parse an HTTP `Retry-After` header delta-seconds value into milliseconds without panicking.
///
/// Supports non-negative integer seconds (e.g., `"3"`) and simple decimal seconds
/// (e.g., `"1.5"` -> `1500` ms). HTTP-date strings, negative numbers, or malformed
/// values return `None` so callers fall back to deterministic policy backoff.
pub fn parse_retry_after_ms(header: &str) -> Option<u64> {
    let trimmed = header.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') || trimmed.starts_with('+') {
        return None;
    }
    if let Some((whole, frac)) = trimmed.split_once('.') {
        if whole.is_empty()
            || frac.is_empty()
            || !whole.bytes().all(|b| b.is_ascii_digit())
            || !frac.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let secs = whole.parse::<u64>().unwrap_or(u64::MAX);
        let mut frac_ms: u64 = 0;
        let mut scale: u64 = 100;
        for b in frac.bytes().take(3) {
            frac_ms = frac_ms.saturating_add(u64::from(b - b'0').saturating_mul(scale));
            scale /= 10;
        }
        return Some(
            secs.saturating_mul(1_000)
                .saturating_add(frac_ms)
                .min(MAX_PARSED_RETRY_AFTER_MS),
        );
    }
    if !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let secs = trimmed.parse::<u64>().unwrap_or(u64::MAX);
    Some(secs.saturating_mul(1_000).min(MAX_PARSED_RETRY_AFTER_MS))
}

/// Validate a non-secret model identifier against BurnOS's strict protocol rules
/// (mirrors `Burnos/src/cloud/protocol.rs::valid_model` plus unified [`PrivacyGuard`]).
pub fn validate_model_id(
    model_id: &str,
    provider: &ProviderId,
    guard: &dyn PrivacyGuard,
) -> Result<(), ProviderError> {
    if guard.detect_sensitivity(model_id).is_some() {
        return Err(ProviderError::new(
            ProviderErrorKind::PrivacyBlocked,
            provider.clone(),
            "Model identifier looked like a secret and was blocked.",
        ));
    }
    let valid_chars = (1..=180).contains(&model_id.len())
        && model_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-:/+".contains(&b))
        && !model_id.starts_with(['-', ':', '/', '.'])
        && !model_id.contains("..");
    if !valid_chars {
        return Err(ProviderError::new(
            ProviderErrorKind::CapabilityMismatch,
            provider.clone(),
            format!(
                "Selected model identifier is invalid for {}. Choose a valid model.",
                provider.display_name()
            ),
        ));
    }
    Ok(())
}

/// Scrub arbitrary text for safe voice-first diagnostics: enforces [`PrivacyGuard`],
/// strips ANSI escape sequences, collapses control characters/newlines, and clips length.
pub fn scrub_voice_text(raw: &str, guard: &dyn PrivacyGuard) -> String {
    let redacted = guard.redact_for_diagnostics(raw);
    let stripped = strip_ansi_basic(&redacted);
    let mut cleaned = String::with_capacity(stripped.len().min(MAX_VOICE_DIAGNOSTIC_CHARS));
    let mut prev_space = true;
    for ch in stripped.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space {
                cleaned.push(' ');
                prev_space = true;
            }
        } else {
            cleaned.push(ch);
            prev_space = false;
        }
        if cleaned.chars().count() >= MAX_VOICE_DIAGNOSTIC_CHARS {
            break;
        }
    }
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "Provider request could not be completed.".into()
    } else {
        trimmed.to_owned()
    }
}

/// Produce a concise, credential-free voice notice for a classified failure on `provider`.
pub fn default_voice_notice(provider: &ProviderId, kind: ProviderErrorKind) -> String {
    let name = provider.display_name();
    match kind {
        ProviderErrorKind::TransientRateLimit { .. } => {
            format!("{name} reached a rate limit. Try again shortly or say use local.")
        }
        ProviderErrorKind::TransientTimeout => {
            format!("{name} took too long to reply. Try again or say use local.")
        }
        ProviderErrorKind::HardOutage => {
            format!("Could not reach {name}. Check the connection or say use local.")
        }
        ProviderErrorKind::AuthDenied => {
            format!("Access was denied for {name}. Check the session approval or say use local.")
        }
        ProviderErrorKind::BillingExhausted => {
            format!("{name} requires available credit for this model. Say use local to continue.")
        }
        ProviderErrorKind::CapabilityMismatch => {
            format!("{name} does not support this request or model. Choose another model.")
        }
        ProviderErrorKind::PrivacyBlocked => {
            "Blocked sensitive content before it could leave the privacy boundary.".into()
        }
        ProviderErrorKind::MalformedStream => {
            format!("{name} returned an incomplete or unreadable reply. Please try again.")
        }
        ProviderErrorKind::RedirectRefused => {
            format!("{name} attempted a redirect. BurnOS stopped before following it.")
        }
        ProviderErrorKind::Cancelled => "Stopped the active model request.".into(),
        ProviderErrorKind::Unimplemented => {
            format!("{name} continuity handler is not available yet.")
        }
    }
}

/// Classify an HTTP status code from a macOS or Windows transport into a typed,
/// privacy-safe [`ProviderError`].
///
/// `raw_detail` is intentionally inspected ONLY through [`PrivacyGuard`] and never
/// copied verbatim into `safe_summary` so raw upstream error payloads or leaked headers
/// can never reach voice diagnostics.
pub fn classify_http_status(
    provider: ProviderId,
    _platform: PlatformProfile,
    status_code: u16,
    retry_after_header: Option<&str>,
    raw_detail: Option<&str>,
    guard: &dyn PrivacyGuard,
) -> ProviderError {
    let kind = match status_code {
        300..=399 => ProviderErrorKind::RedirectRefused,
        401 | 403 => ProviderErrorKind::AuthDenied,
        402 => ProviderErrorKind::BillingExhausted,
        408 | 504 => ProviderErrorKind::TransientTimeout,
        429 => ProviderErrorKind::TransientRateLimit {
            retry_after_ms: retry_after_header.and_then(parse_retry_after_ms),
        },
        400 | 404 | 422 => ProviderErrorKind::CapabilityMismatch,
        500..=599 => ProviderErrorKind::HardOutage,
        _ => ProviderErrorKind::HardOutage,
    };
    let _ = raw_detail.map(|d| guard.detect_sensitivity(d));
    let summary = scrub_voice_text(&default_voice_notice(&provider, kind), guard);
    ProviderError::new(kind, provider, summary)
}

/// Classify a platform-specific OS transport error (`NSURLSession` on macOS or
/// `WinHTTP` on Windows) into an equivalent cross-platform [`ProviderError`].
pub fn classify_platform_transport_error(
    provider: ProviderId,
    fault: PlatformTransportError,
    guard: &dyn PrivacyGuard,
) -> ProviderError {
    let kind = match fault {
        PlatformTransportError::MacOs(mac) => match mac {
            MacOsTransportError::TimedOut => ProviderErrorKind::TransientTimeout,
            MacOsTransportError::Cancelled => ProviderErrorKind::Cancelled,
            MacOsTransportError::RedirectAttempted => ProviderErrorKind::RedirectRefused,
            MacOsTransportError::CannotFindHost
            | MacOsTransportError::CannotConnectToHost
            | MacOsTransportError::NetworkConnectionLost
            | MacOsTransportError::SecureConnectionFailed => ProviderErrorKind::HardOutage,
        },
        PlatformTransportError::Windows(win) => match win {
            WindowsTransportError::Timeout => ProviderErrorKind::TransientTimeout,
            WindowsTransportError::OperationCancelled => ProviderErrorKind::Cancelled,
            WindowsTransportError::RedirectFailed => ProviderErrorKind::RedirectRefused,
            WindowsTransportError::NameNotResolved
            | WindowsTransportError::CannotConnect
            | WindowsTransportError::ProxyUnavailable
            | WindowsTransportError::SecureFailure => ProviderErrorKind::HardOutage,
        },
    };
    let summary = scrub_voice_text(&default_voice_notice(&provider, kind), guard);
    ProviderError::new(kind, provider, summary)
}

/// Sanitize any [`ProviderError`] emitted by an underlying [`crate::continuity::traits::ModelProvider`]
/// so credentials, ANSI escapes, or raw server internals can never leak into callers or voice UX.
pub fn sanitize_provider_error(err: ProviderError, guard: &dyn PrivacyGuard) -> ProviderError {
    let safe_summary = if guard.detect_sensitivity(&err.safe_summary).is_some()
        || err.safe_summary.trim().is_empty()
    {
        scrub_voice_text(&default_voice_notice(&err.provider, err.kind), guard)
    } else {
        scrub_voice_text(&err.safe_summary, guard)
    };
    ProviderError::new(err.kind, err.provider, safe_summary)
}
