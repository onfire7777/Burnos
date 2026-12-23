use crate::adapters::core::*;
use iri_string::types::{UriAbsoluteStr, UriReferenceStr};
use std::net::IpAddr;

#[derive(Clone, Debug)]
pub enum EndpointPolicy {
    PublicHttpsOnly,
    #[cfg(test)]
    LoopbackFixtureOnly {
        allowed_ports: Vec<u16>,
    },
}
#[derive(Clone, Debug)]
pub(super) struct Endpoint {
    pub url: String,
    pub domain: String,
}

pub(super) fn denied() -> AdapterError {
    AdapterError::PolicyDenied {
        reason: "Address or redirect is outside the reviewed scope".into(),
    }
}

/// Positive DNS-name policy, not a substitute for address pinning at connect time.
fn domain_ok(host: &str) -> bool {
    host.len() <= 253
        && host.contains('.')
        && host.split('.').all(|s| {
            (1..=63).contains(&s.len())
                && !s.starts_with('-')
                && !s.ends_with('-')
                && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
        && host.rsplit('.').next().is_some_and(|tld| {
            tld.len() >= 2
                && tld.bytes().all(|b| b.is_ascii_alphabetic())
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
                )
        })
}

pub(super) fn public_address(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(ip) => !matches!(
            ip.octets(),
            [0 | 10 | 127 | 224..=255, ..]
                | [100, 64..=127, ..]
                | [169, 254, ..]
                | [172, 16..=31, ..]
                | [192, 0 | 168, ..]
                | [192, 88, 99, _]
                | [198, 18 | 19, ..]
                | [198, 51, 100, _]
                | [203, 0, 113, _]
        ),
        // Current global unicast space only; exclude special assignments,
        // documentation, mapped/translation and transition mechanisms.
        IpAddr::V6(ip) => {
            matches!(ip.segments()[0], 0x2000..=0x3fff)
                && !matches!(
                    ip.segments(),
                    [0x2001, 0..=0x1ff | 0xdb8, ..] | [0x2002, ..] | [0x3fff, 0..=0xfff, ..]
                )
        }
    }
}

fn safe_query(query: &str) -> bool {
    let mut seen = std::collections::BTreeSet::new();
    query.len() <= 384
        && query.split('&').all(|pair| {
            pair.split_once('=').is_some_and(|(k, v)| {
                matches!(k, "page" | "id" | "lang" | "v" | "section" | "q")
                    && seen.insert(k)
                    && (1..=96).contains(&v.len())
                    && !v.to_ascii_lowercase().contains("bearer+")
                    && v.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-._~+".contains(&b))
            })
        })
}
impl EndpointPolicy {
    /// Check a URL used for attribution only; this grants no permission to fetch it.
    pub(in crate::adapters) fn canonical_public_url(raw: &str) -> bool {
        Self::PublicHttpsOnly
            .validate(raw)
            .is_ok_and(|ep| ep.url == raw)
    }

    pub(super) fn validate(&self, raw: &str) -> Result<Endpoint, AdapterError> {
        if raw.len() > 2048 || raw.chars().any(char::is_control) {
            return Err(denied());
        }
        let raw = raw.split('#').next().unwrap_or_default();
        let uri = UriAbsoluteStr::new(raw).map_err(|_| denied())?;
        let scheme = uri.scheme_str().to_ascii_lowercase();
        let authority = uri.authority_str().ok_or_else(denied)?.to_ascii_lowercase();
        let domain = match self {
            Self::PublicHttpsOnly if scheme == "https" && domain_ok(&authority) => {
                authority.clone()
            }
            #[cfg(test)]
            Self::LoopbackFixtureOnly { allowed_ports } if scheme == "http" => {
                let (host, port) = authority.rsplit_once(':').ok_or_else(denied)?;
                if !matches!(host, "127.0.0.1" | "[::1]")
                    || !allowed_ports
                        .iter()
                        .any(|p| *p != 0 && p.to_string() == port)
                {
                    return Err(denied());
                }
                host.into()
            }
            _ => return Err(denied()),
        };
        let path = match uri.path_str() {
            "" => "/",
            p => p,
        };
        if path.starts_with("//")
            || path.split('/').any(|v| matches!(v, "." | ".."))
            || path.as_bytes().windows(3).any(|w| {
                w[0] == b'%'
                    && u8::from_str_radix(std::str::from_utf8(&w[1..]).unwrap_or(""), 16)
                        .map_or(true, |b| b != b' ' && b < 0x80)
            })
            || redact_secrets(raw, &[]) != raw
        {
            return Err(denied());
        }
        let mut url = format!("{scheme}://{authority}{path}");
        if let Some(q) = uri.query_str() {
            if !safe_query(q) {
                return Err(denied());
            }
            url.push('?');
            url.push_str(q);
        }
        Ok(Endpoint { url, domain })
    }
    pub(super) fn redirect(
        &self,
        from: &Endpoint,
        location: &str,
    ) -> Result<Endpoint, AdapterError> {
        if location.is_empty() || location.len() > 2048 || location.starts_with("///") {
            return Err(denied());
        }
        let base = UriAbsoluteStr::new(&from.url).map_err(|_| denied())?;
        let relative = UriReferenceStr::new(location).map_err(|_| denied())?;
        let next = self.validate(&relative.resolve_against(base).to_string())?;
        let dest = UriAbsoluteStr::new(&next.url).map_err(|_| denied())?;
        if base.scheme_str() != dest.scheme_str()
            || base.authority_str() != dest.authority_str()
            || next.url == from.url
        {
            return Err(denied());
        }
        Ok(next)
    }
}
