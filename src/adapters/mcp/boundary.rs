//! Shared policy for the two connector adapters. Nothing here grants authority
//! based on peer descriptions, hints, token contents or model-supplied flags.
use crate::adapters::core::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
pub(crate) type Fallible<T> = Result<T, AdapterError>;
pub(crate) fn malformed() -> AdapterError {
    AdapterError::MalformedPayload {
        reason: "Invalid connector response".into(),
    }
}
pub(crate) fn denied() -> AdapterError {
    AdapterError::PolicyDenied {
        reason: "Review the target, permissions and arguments first".into(),
    }
}
pub(crate) fn offline() -> AdapterError {
    AdapterError::Transport {
        message: "Connector unavailable".into(),
    }
}
pub(crate) fn size(n: usize) -> AdapterError {
    AdapterError::SizeLimitExceeded { limit_bytes: n }
}
pub(crate) fn timeout() -> AdapterError {
    AdapterError::Timeout {
        stage: "connector",
        elapsed_ms: 0,
    }
}
pub(crate) fn millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
pub(crate) fn label(s: &str) -> bool {
    (1..=80).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        && redact_secrets(s, &[]) == s
}
pub(crate) fn text<'a>(v: &'a Value, k: &str) -> Fallible<&'a str> {
    v[k].as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(malformed)
}
pub(crate) fn id<'a>(v: &'a Value, k: &str) -> Fallible<&'a str> {
    text(v, k).and_then(|s| if label(s) { Ok(s) } else { Err(malformed()) })
}
pub(crate) fn digest(v: &Value) -> String {
    crate::hash_bytes(v.to_string().as_bytes())
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Read,
    Write,
    Admin,
}
impl Scope {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Admin => "admin",
        }
    }
}

/// Issued only by the trusted, post-confirmation desktop path. Move-only;
/// never serialize, cache across turns or construct from tool arguments.
pub struct Approval {
    binding: String,
    valid_until: Instant,
    turn: CancelToken,
    key: String,
}
impl Approval {
    pub(crate) fn issue(binding: String, c: &CancelToken) -> Fallible<Self> {
        c.check()?;
        Ok(Self {
            binding,
            valid_until: Instant::now() + Duration::from_secs(30),
            turn: c.clone(),
            key: nonce()?,
        })
    }
    pub(crate) fn consume(self, binding: &str, c: &CancelToken) -> Fallible<String> {
        c.check()?;
        self.turn.check()?;
        if self.binding != binding
            || Instant::now() >= self.valid_until
            || !std::sync::Arc::ptr_eq(&self.turn.as_atomic(), &c.as_atomic())
        {
            return Err(denied());
        }
        Ok(self.key)
    }
}
pub(crate) fn nonce() -> Fallible<String> {
    use base64::prelude::{BASE64_URL_SAFE_NO_PAD as URL, Engine};
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).map_err(|_| offline())?;
    Ok(URL.encode(b))
}

pub(crate) struct Run<'a> {
    pub cancel: &'a CancelToken,
    pub progress: Option<&'a dyn ProgressSink>,
    pub until: Instant,
    adapter: &'static str,
}
impl<'a> Run<'a> {
    pub fn new(
        adapter: &'static str,
        d: Duration,
        cancel: &'a CancelToken,
        progress: Option<&'a dyn ProgressSink>,
    ) -> Self {
        Self {
            adapter,
            cancel,
            progress,
            until: Instant::now() + d.min(Duration::from_secs(60)),
        }
    }
    pub fn left(&self) -> Fallible<Duration> {
        self.cancel.check()?;
        self.until
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(timeout)
    }
    pub fn stage(&self, name: &str) -> Fallible<()> {
        self.update(name, None, None, name)
    }
    pub fn update(
        &self,
        stage: &str,
        completed: Option<u64>,
        total: Option<u64>,
        msg: &str,
    ) -> Fallible<()> {
        self.left()?;
        if let Some(p) = self.progress {
            p.emit(ProgressUpdate {
                adapter: self.adapter.into(),
                stage: stage.into(),
                completed,
                total,
                message: msg.chars().take(140).collect(),
            })
        }
        self.left().map(|_| ())
    }
}
/// Scan decoded strings (including keys), not escaped JSON. Never use peer
/// text for spoken feedback. Reject duplicate keys introduced by redaction.
pub(crate) fn sanitize(v: &mut Value, secrets: &[&str]) -> Fallible<Vec<String>> {
    fn record(flags: &mut Vec<String>, text: &str) {
        for flag in scan_untrusted_text(text) {
            if !flags.contains(&flag) {
                flags.push(flag);
            }
        }
    }
    fn walk(v: &mut Value, s: &[&str], flags: &mut Vec<String>) -> Fallible<()> {
        match v {
            Value::String(t) => {
                record(flags, t);
                *t = redact_secrets(t, s);
            }
            Value::Array(a) => {
                for x in a {
                    walk(x, s, flags)?
                }
            }
            Value::Object(o) => {
                for (k, x) in o.iter_mut() {
                    if redact_secrets(k, s) != *k {
                        return Err(malformed());
                    }
                    record(flags, k);
                    walk(x, s, flags)?
                }
            }
            _ => (),
        };
        Ok(())
    }
    let mut flags = vec![];
    walk(v, secrets, &mut flags)?;
    flags.sort();
    flags.dedup();
    Ok(flags)
}
pub(crate) fn result<T>(
    data: T,
    sources: Vec<SourceAttribution>,
    outcome: DeliveryOutcome,
    headline: String,
) -> AdapterResult<T> {
    let mut warnings: Vec<_> = sources
        .iter()
        .flat_map(|s| s.injection_flags.iter().cloned())
        .collect();
    warnings.sort();
    warnings.dedup();
    if outcome == DeliveryOutcome::Unknown {
        warnings.push("Check delivery before trying again".into())
    }
    let spoken = SpokenSummary {
        headline,
        follow_up_hint: Some("Say check source for details.".into()),
        has_warnings: !warnings.is_empty(),
    };
    AdapterResult {
        data,
        spoken,
        sources,
        outcome,
        warnings,
        truncated: false,
    }
}
/// No passwords, ports, numeric addresses, queries, fragments or ambiguous paths.
/// The trusted OS transport must also pin public DNS answers, validate TLS,
/// and disable redirects, cookies, credential fallback and implicit retries.
pub(crate) fn origin(url: &str) -> Fallible<&str> {
    use iri_string::types::UriAbsoluteStr;
    if url.len() > 2048
        || !url.starts_with("https://")
        || url.contains('%')
        || url.split('/').any(|s| matches!(s, "." | ".."))
    {
        return Err(denied());
    }
    let u = UriAbsoluteStr::new(url).map_err(|_| denied())?;
    let host = u.authority_str().ok_or_else(denied)?;
    if u.query_str().is_some()
        || host.len() > 253
        || !host.contains('.')
        || host.split('.').any(|h| {
            h.is_empty()
                || h.len() > 63
                || h.starts_with('-')
                || h.ends_with('-')
                || !h
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
    {
        return Err(denied());
    }
    let last = host.rsplit('.').next().ok_or_else(denied)?;
    if !last.bytes().all(|b| b.is_ascii_lowercase())
        || matches!(
            last,
            "localhost" | "internal" | "local" | "lan" | "home" | "arpa" | "onion"
        )
    {
        return Err(denied());
    }
    Ok(&url[..8 + host.len()])
}

/// Reject duplicate keys before serde_json can silently overwrite a decision.
pub(crate) fn parse_json(bytes: &[u8]) -> Fallible<Value> {
    use serde::de::{self, MapAccess, SeqAccess, Visitor};
    struct Unique(Value);
    impl<'de> Deserialize<'de> for Unique {
        fn deserialize<D: de::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            d.deserialize_any(Strict)
        }
    }
    struct Strict;
    impl<'de> Visitor<'de> for Strict {
        type Value = Unique;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("bounded JSON")
        }
        fn visit_unit<E>(self) -> Result<Unique, E> {
            Ok(Unique(Value::Null))
        }
        fn visit_bool<E>(self, v: bool) -> Result<Unique, E> {
            Ok(Unique(v.into()))
        }
        fn visit_f64<E>(self, v: f64) -> Result<Unique, E> {
            Ok(Unique(v.into()))
        }
        fn visit_i64<E>(self, v: i64) -> Result<Unique, E> {
            Ok(Unique(v.into()))
        }
        fn visit_u64<E>(self, v: u64) -> Result<Unique, E> {
            Ok(Unique(v.into()))
        }
        fn visit_str<E>(self, v: &str) -> Result<Unique, E> {
            Ok(Unique(v.into()))
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Unique, A::Error> {
            let mut out = vec![];
            while let Some(Unique(x)) = a.next_element()? {
                if out.len() >= 4096 {
                    return Err(de::Error::custom("array"));
                }
                out.push(x)
            }
            Ok(Unique(Value::Array(out)))
        }
        fn visit_map<A: MapAccess<'de>>(self, mut m: A) -> Result<Unique, A::Error> {
            let mut out = serde_json::Map::new();
            while let Some(k) = m.next_key::<String>()? {
                if k.len() > 256 || out.len() >= 1024 || out.contains_key(&k) {
                    return Err(de::Error::custom("key"));
                }
                out.insert(k, m.next_value::<Unique>()?.0);
            }
            Ok(Unique(Value::Object(out)))
        }
    }
    // Bound nesting and aggregate allocation before descending in debug builds.
    let (mut depth, mut quoted, mut escape, mut nodes) = (0usize, false, false, 0usize);
    for &ch in bytes {
        if escape {
            escape = false;
            continue;
        }
        match ch {
            b'\\' if quoted => escape = true,
            b'"' => quoted = !quoted,
            _ if quoted => (),
            b'[' | b'{' => {
                depth += 1;
                nodes += 1
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            b',' => nodes += 1,
            _ => (),
        }
        if depth > 32 || nodes > 32768 {
            return Err(malformed());
        }
    }
    serde_json::from_slice::<Unique>(bytes)
        .map(|x| x.0)
        .map_err(|_| malformed())
}
