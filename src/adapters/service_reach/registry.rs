use super::*;
#[derive(Clone)]
pub struct Operation {
    pub(super) name: String,
    pub(super) scope: Scope,
    pub(super) input: JsonSchemaSpec,
    pub(super) output: JsonSchemaSpec,
}
impl Operation {
    pub fn new(name: &str, scope: Scope, input: &Value, output: &Value) -> Fallible<Self> {
        if !label(name) {
            return Err(denied());
        }
        Ok(Self {
            name: name.into(),
            scope,
            input: JsonSchemaSpec::parse(input)?,
            output: JsonSchemaSpec::parse(output)?,
        })
    }
}
pub(super) struct Service {
    pub resource: String,
    pub issuer: String,
    pub client: String,
    pub redirect: String,
    pub ops: BTreeMap<String, Operation>,
}
#[derive(Default)]
pub struct ServiceCatalog(pub(super) BTreeMap<String, Service>);
impl ServiceCatalog {
    /// Only the host can populate this catalog. Never register URLs from discovery.
    pub fn register(
        &mut self,
        slug: &str,
        resource: &str,
        issuer: &str,
        client: &str,
        redirect: &str,
        operations: Vec<Operation>,
    ) -> Fallible<()> {
        origin(resource)?;
        origin(redirect)?;
        if origin(issuer)? != issuer
            || !label(slug)
            || !label(client)
            || self.0.contains_key(slug)
            || self.0.len() >= 64
            || !(1..=256).contains(&operations.len())
        {
            return Err(denied());
        }
        let mut ops = BTreeMap::new();
        for op in operations {
            if ops.insert(op.name.clone(), op).is_some() {
                return Err(denied());
            }
        }
        self.0.insert(
            slug.into(),
            Service {
                resource: resource.into(),
                issuer: issuer.into(),
                client: client.into(),
                redirect: redirect.into(),
                ops,
            },
        );
        Ok(())
    }
    pub(super) fn get(&self, slug: &str) -> Fallible<&Service> {
        self.0.get(slug).ok_or_else(denied)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum AccountStatus {
    Active,
    Disabled,
    Revoked,
    Expired,
}
#[derive(Clone, Debug, Serialize)]
pub struct ServiceAccount {
    pub service_slug: String,
    pub account_alias: String,
    pub status: AccountStatus,
    pub scopes: Vec<Scope>,
    pub grant_id: String,
    pub expires_ms: u64,
}
#[derive(Default)]
pub struct AccountStore(pub(super) BTreeMap<(String, String), ServiceAccount>);
#[derive(Serialize)]
pub enum Change {
    Connect(Vec<Scope>),
    Reconnect(Vec<Scope>),
    Rename(String),
    Enable,
    Disable,
    Revoke,
    Remove,
    Refresh,
}
impl ServiceReachClient {
    fn view(&self, a: &ServiceAccount) -> ServiceAccount {
        let mut a = a.clone();
        if a.status == AccountStatus::Active && a.expires_ms <= (self.clock)() {
            a.status = AccountStatus::Expired
        }
        a
    }
    pub fn status(&self) -> AdapterResult<Vec<ServiceAccount>> {
        self.accounts(None)
    }
    pub fn list_accounts(&self, slug: &str) -> Fallible<AdapterResult<Vec<ServiceAccount>>> {
        self.catalog.get(slug)?;
        Ok(self.accounts(Some(slug)))
    }
    fn accounts(&self, slug: Option<&str>) -> AdapterResult<Vec<ServiceAccount>> {
        let data: Vec<_> = self
            .store
            .0
            .values()
            .filter(|a| slug.is_none_or(|s| s == a.service_slug))
            .map(|a| self.view(a))
            .collect();
        let sources = data
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let mut src = self.source(
                    &a.service_slug,
                    &a.account_alias,
                    "status",
                    &json!(a),
                    vec![],
                );
                src.citation_id = format!("S{}", i + 1);
                src.trust = TrustLevel::LocalData;
                src
            })
            .collect();
        let say = format!("There are {} linked accounts.", data.len());
        result(data, sources, DeliveryOutcome::ReadOnly, say)
    }
    pub(super) fn account(&self, slug: &str, alias: Option<&str>) -> Fallible<ServiceAccount> {
        self.catalog.get(slug)?;
        let need = || AdapterError::AuthRequired {
            service: slug.into(),
            challenge: None,
        };
        if let Some(a) = alias {
            if !label(a) {
                return Err(denied());
            }
            return self
                .store
                .0
                .get(&(slug.into(), a.into()))
                .map(|v| self.view(v))
                .ok_or_else(need);
        }
        let mut matches = self.store.0.values().filter(|a| a.service_slug == slug);
        let first = matches.next().ok_or_else(need)?;
        if matches.next().is_some() {
            return Err(AdapterError::AccountAmbiguous {
                service: slug.into(),
                candidates: self
                    .store
                    .0
                    .values()
                    .filter(|a| a.service_slug == slug)
                    .map(|a| a.account_alias.clone())
                    .collect(),
            });
        }
        Ok(self.view(first))
    }
    /// Trusted edge only, after a fresh spoken confirmation of alias and effect.
    pub fn confirm_change(
        &self,
        slug: &str,
        alias: &str,
        change: &Change,
        c: &CancelToken,
    ) -> Fallible<Approval> {
        let service = self.catalog.get(slug)?;
        if !label(alias) {
            return Err(denied());
        }
        let exists = self.store.0.contains_key(&(slug.into(), alias.into()));
        if matches!(change, Change::Connect(_)) == exists || (!exists && self.store.0.len() >= 64) {
            return Err(denied());
        }
        match change {
            Change::Connect(scopes) | Change::Reconnect(scopes) => {
                if scopes.is_empty()
                    || scopes.len() > 3
                    || scopes.iter().enumerate().any(|(i, s)| {
                        scopes[..i].contains(s) || !service.ops.values().any(|op| op.scope == *s)
                    })
                {
                    return Err(denied());
                }
            }
            Change::Rename(name)
                if !label(name) || self.store.0.contains_key(&(slug.into(), name.clone())) =>
            {
                return Err(denied());
            }
            _ => (),
        }
        Approval::issue(self.binding(slug, alias, &json!(change)), c)
    }
    pub(super) fn changed(&mut self) {
        self.revision += 1;
        self.pending = None;
    }
    pub(super) fn revoked(&mut self, a: &ServiceAccount) -> AdapterError {
        self.vault.remove(&a.grant_id);
        if let Some(v) = self
            .store
            .0
            .get_mut(&(a.service_slug.clone(), a.account_alias.clone()))
        {
            v.status = AccountStatus::Revoked
        }
        self.changed();
        AdapterError::GrantRevoked {
            service: a.service_slug.clone(),
            account: a.account_alias.clone(),
        }
    }
    /// Revoke removes the local grant; this is not a claim of provider-side revocation.
    pub fn manage_connections(
        &mut self,
        slug: &str,
        alias: &str,
        change: Change,
        a: Approval,
        c: &CancelToken,
    ) -> Fallible<AdapterResult<Vec<ServiceAccount>>> {
        a.consume(&self.binding(slug, alias, &json!(change)), c)?;
        let mut account = self.account(slug, Some(alias))?;
        let key = (slug.to_owned(), alias.to_owned());
        match change {
            Change::Remove | Change::Revoke => {
                self.revoked(&account);
                if matches!(change, Change::Remove) {
                    self.store.0.remove(&key);
                }
            }
            Change::Rename(to) => {
                self.store.0.remove(&key);
                account.account_alias = to.clone();
                self.store.0.insert((slug.into(), to), account);
            }
            Change::Enable | Change::Disable if account.status != AccountStatus::Revoked => {
                account.status = if matches!(change, Change::Enable) {
                    AccountStatus::Active
                } else {
                    AccountStatus::Disabled
                };
                self.store.0.insert(key, account);
            }
            _ => return Err(denied()),
        }
        self.changed();
        let mut r = self.list_accounts(slug)?;
        r.outcome = DeliveryOutcome::Verified;
        r.spoken.headline = "Local connection settings updated.".into();
        Ok(r)
    }
    pub fn rename_account(
        &mut self,
        s: &str,
        alias: &str,
        to: String,
        a: Approval,
        c: &CancelToken,
    ) -> Fallible<AdapterResult<Vec<ServiceAccount>>> {
        self.manage_connections(s, alias, Change::Rename(to), a, c)
    }
    pub fn set_enabled(
        &mut self,
        s: &str,
        alias: &str,
        on: bool,
        a: Approval,
        c: &CancelToken,
    ) -> Fallible<AdapterResult<Vec<ServiceAccount>>> {
        self.manage_connections(
            s,
            alias,
            if on { Change::Enable } else { Change::Disable },
            a,
            c,
        )
    }
    pub fn revoke(
        &mut self,
        s: &str,
        alias: &str,
        a: Approval,
        c: &CancelToken,
    ) -> Fallible<AdapterResult<Vec<ServiceAccount>>> {
        self.manage_connections(s, alias, Change::Revoke, a, c)
    }
}
