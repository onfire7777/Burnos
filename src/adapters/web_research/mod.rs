//! Stateless, reviewed research requests. No provider keys, ambient browser
//! state, autonomous DNS, external I/O implementation or tool registration.
mod cite;
mod extract;
mod policy;
mod search;
#[cfg(test)]
mod tests;
use super::core::*;
pub use cite::*;
pub use extract::*;
pub use policy::EndpointPolicy;
use policy::{Endpoint, denied};
pub use search::*;
use std::{
    net::IpAddr,
    time::{Duration, Instant},
};

/// Trusted platform seam. Resolve within the given budget and return a single
/// pinned peer and its transport. That transport MUST use only that peer with
/// TLS validation for the requested name, no second lookup, proxies, cookies,
/// credentials or redirects. It must poll cancellation, cap reads and close on
/// timeout. No fall-back to an unpinned public HttpTransport.
pub trait PublicRoutes: Send + Sync {
    fn pin(
        &self,
        host: &str,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<(IpAddr, Box<dyn HttpTransport + '_>), AdapterError>;
}
#[derive(Clone)]
enum Route<'a> {
    Reviewed(&'a dyn PublicRoutes, &'a [String]),
    #[cfg(test)]
    Fixture(&'a dyn HttpTransport),
}
/// Public routes require explicit URL review and an address-pinning transport.
/// Loopback is only a unit-test facility, not a debug-build policy exception.
/// ```compile_fail
/// let _ = burnos::adapters::web_research::WebClient::loopback;
/// ```
#[derive(Clone)]
pub struct WebClient<'a> {
    route: Route<'a>,
    policy: EndpointPolicy,
    time: u64,
    timeout: Duration,
}
fn schema(field: &str) -> AdapterError {
    AdapterError::SchemaViolation {
        field: field.into(),
        reason: "Invalid or out-of-range research input".into(),
    }
}
fn malformed() -> AdapterError {
    AdapterError::MalformedPayload {
        reason: "Invalid, incomplete or overly complex research payload".into(),
    }
}
fn unsupported() -> AdapterError {
    AdapterError::UnsupportedContent {
        reason: "Unsupported media type or encoding".into(),
    }
}
fn safe_error(e: AdapterError) -> AdapterError {
    match e {
        AdapterError::Timeout { elapsed_ms, .. } => AdapterError::Timeout {
            stage: "research_request",
            elapsed_ms,
        },
        AdapterError::Cancelled | AdapterError::SizeLimitExceeded { .. } => e,
        AdapterError::PolicyDenied { .. } => denied(),
        _ => AdapterError::Transport {
            message: "Research request failed".into(),
        },
    }
}
fn mime(response: &HttpResponse) -> Result<String, AdapterError> {
    let kind = response
        .headers
        .get("content-type")
        .ok_or_else(unsupported)?;
    Ok(kind
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase())
}
struct Turn<'a> {
    cancel: &'a CancelToken,
    sink: Option<&'a dyn ProgressSink>,
    started: Instant,
    deadline: Instant,
    adapter: &'static str,
}
impl Turn<'_> {
    fn left(&self) -> Result<Duration, AdapterError> {
        self.cancel.check()?;
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| AdapterError::Timeout {
                stage: "research",
                elapsed_ms: self.started.elapsed().as_millis().min(u64::MAX as u128) as u64,
            })
    }
    fn emit(&self, stage: &str, msg: &str, i: usize, n: usize) -> Result<(), AdapterError> {
        self.left()?;
        if let Some(s) = self.sink {
            s.emit(ProgressUpdate {
                adapter: self.adapter.into(),
                stage: stage.into(),
                message: msg.into(),
                completed: Some(i as u64),
                total: Some(n as u64),
            })
        }
        self.left()?;
        Ok(())
    }
}
impl<'a> WebClient<'a> {
    /// The caller supplies reviewed canonical URLs, including the exact search
    /// endpoint. Results are leads, not grants to fetch them.
    pub fn public(
        routes: &'a dyn PublicRoutes,
        reviewed_urls: &'a [String],
        retrieved_at_ms: u64,
    ) -> Self {
        Self {
            route: Route::Reviewed(routes, reviewed_urls),
            policy: EndpointPolicy::PublicHttpsOnly,
            time: retrieved_at_ms,
            timeout: Duration::from_secs(12),
        }
    }
    #[cfg(test)]
    pub fn loopback(
        transport: &'a dyn HttpTransport,
        allowed_ports: Vec<u16>,
        retrieved_at_ms: u64,
    ) -> Self {
        Self {
            route: Route::Fixture(transport),
            policy: EndpointPolicy::LoopbackFixtureOnly { allowed_ports },
            time: retrieved_at_ms,
            timeout: Duration::from_secs(12),
        }
    }
    pub fn with_timeout(mut self, limit: Duration) -> Self {
        self.timeout = self.timeout.min(limit);
        self
    }
    fn reviewed(&self, url: &str) -> Result<Endpoint, AdapterError> {
        let endpoint = self.policy.validate(url)?;
        match self.route {
            Route::Reviewed(_, urls) if !urls.contains(&endpoint.url) => Err(denied()),
            _ => Ok(endpoint),
        }
    }
    fn request(
        &self,
        ep: &Endpoint,
        body: Option<Vec<u8>>,
        turn: &Turn,
    ) -> Result<HttpResponse, AdapterError> {
        let search = body.is_some();
        let mut req = HttpRequest {
            method: if search {
                HttpMethod::Post
            } else {
                HttpMethod::Get
            },
            url: ep.url.clone(),
            headers: Default::default(),
            body,
            allow_redirects: 0,
        };
        if search {
            req.headers
                .insert("content-type".into(), "application/json".into());
        }
        let pinned;
        let transport = match self.route {
            Route::Reviewed(routes, _) => {
                let (addr, t) = routes
                    .pin(
                        &ep.domain,
                        turn.left()?.min(Duration::from_secs(3)),
                        turn.cancel,
                    )
                    .map_err(safe_error)?;
                if !policy::public_address(addr) {
                    return Err(denied());
                }
                pinned = t;
                pinned.as_ref()
            }
            #[cfg(test)]
            Route::Fixture(t) => t,
        };
        let remaining = turn.left()?;
        let budget = TimeoutBudget {
            connect_timeout: remaining.min(Duration::from_secs(3)),
            io_timeout: remaining.min(Duration::from_secs(if search { 8 } else { 10 })),
            total_timeout: remaining,
            max_response_bytes: if search {
                512 * 1024
            } else {
                super::pdf::MAX_BYTES
            },
            max_items: if search { 10 } else { 1 },
        };
        let result = transport.execute(&req, &budget, turn.cancel, None);
        turn.left()?;
        let res = result.map_err(safe_error)?;
        if res.final_url != ep.url {
            return Err(denied());
        }
        if res.body.len() > budget.max_response_bytes {
            return Err(AdapterError::SizeLimitExceeded {
                limit_bytes: budget.max_response_bytes,
            });
        }
        if res.truncated
            || res.headers.len() > 128
            || res
                .headers
                .iter()
                .any(|(k, v)| k.len() > 128 || v.len() > 4096 || v.chars().any(char::is_control))
        {
            return Err(malformed());
        }
        if res
            .headers
            .get("content-encoding")
            .is_some_and(|s| !s.eq_ignore_ascii_case("identity"))
        {
            return Err(unsupported());
        }
        Ok(res)
    }
}
fn success(res: &HttpResponse) -> Result<(), AdapterError> {
    if res.status != 200 {
        return Err(AdapterError::HttpStatus {
            status: res.status,
            message: "Source unavailable".into(),
        });
    }
    Ok(())
}
