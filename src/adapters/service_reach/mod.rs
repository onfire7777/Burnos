//! Host-reviewed service connectors. No disk vault, account, browser, DNS or
//! OS HTTP implementation is configured by this module.
mod auth;
mod invoke;
mod registry;
pub use super::mcp::{Approval, Scope};
use super::{
    core::*,
    mcp::{
        JsonSchemaSpec,
        boundary::*,
        transport::{exchange, media},
        validate_arguments,
    },
};
pub use auth::*;
pub use invoke::*;
pub use registry::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc, time::Duration};

pub type ServiceReachAdapter = ServiceReachClient;
pub struct ServiceReachClient {
    catalog: ServiceCatalog,
    store: AccountStore,
    vault: Box<dyn SecretVault>,
    http: Arc<dyn HttpTransport>,
    pending: Option<OAuthFlow>,
    clock: fn() -> u64,
    limit: Duration,
    revision: u64,
    identity: u64,
}
impl ServiceReachClient {
    pub fn new(
        catalog: ServiceCatalog,
        http: Arc<dyn HttpTransport>,
        vault: Box<dyn SecretVault>,
    ) -> Self {
        // Process-local approvals cannot be serialized. Never key them by a reusable address.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self {
            catalog,
            store: AccountStore::default(),
            vault,
            http,
            pending: None,
            clock: millis,
            limit: Duration::from_secs(15),
            revision: 0,
            identity: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        }
    }
    pub fn with_clock(mut self, f: fn() -> u64) -> Self {
        self.clock = f;
        self
    }
    pub fn with_timeout(mut self, d: Duration) -> Self {
        self.limit = d.min(Duration::from_secs(45));
        self
    }
    fn source(
        &self,
        slug: &str,
        alias: &str,
        locator: &str,
        raw: &Value,
        flags: Vec<String>,
    ) -> SourceAttribution {
        SourceAttribution {
            citation_id: "S1".into(),
            kind: SourceKind::ServiceApi,
            source_id: slug.into(),
            display_name: format!("{slug} / {alias}"),
            locator: Some(locator.into()),
            retrieved_at_ms: (self.clock)(),
            content_sha256: digest(raw),
            trust: TrustLevel::UntrustedExternal,
            injection_flags: flags,
        }
    }
    fn binding(&self, slug: &str, alias: &str, action: &Value) -> String {
        digest(&json!([
            "service",
            self.identity,
            self.revision,
            slug,
            alias,
            action
        ]))
    }
    fn auth_run<'a>(&self, c: &'a CancelToken, p: Option<&'a dyn ProgressSink>) -> Run<'a> {
        Run::new("service", self.limit.min(Duration::from_secs(10)), c, p)
    }
}
#[cfg(test)]
mod tests;
