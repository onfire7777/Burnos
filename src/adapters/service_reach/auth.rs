use super::*;
use base64::prelude::{BASE64_URL_SAFE_NO_PAD as URL, Engine};
use sha2::{Digest, Sha256};
/// Deliberately no Debug, Clone or serialization on any credential-bearing type.
pub struct Tokens {
    pub access: String,
    pub refresh: Option<String>,
    pub endpoint: String,
}
pub trait SecretVault: Send {
    fn read(&self, grant: &str) -> Option<&Tokens>;
    fn put(&mut self, grant: String, tokens: Tokens);
    fn remove(&mut self, grant: &str);
}
pub trait OAuthBrowserHandoff {
    fn open(&self, protected_url: &str) -> bool;
}
pub struct Callback<'a> {
    pub state: &'a str,
    pub issuer: &'a str,
    pub code: &'a str,
    pub redirect_uri: &'a str,
}
pub struct OAuthFlow {
    state: String,
    verifier: String,
    expires: u64,
    slug: String,
    alias: String,
    scopes: Vec<Scope>,
    endpoint: String,
    turn: CancelToken,
}
fn form(pairs: &[(&str, &str)]) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for (k, value) in pairs {
        if !out.is_empty() {
            out.push('&')
        }
        out.push_str(k);
        out.push('=');
        for b in value.bytes() {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                out.push(b as char)
            } else {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}
fn auth_req(
    http: &Arc<dyn HttpTransport>,
    url: &str,
    body: Option<String>,
    op: &Run,
) -> Fallible<HttpResponse> {
    let mut headers = BTreeMap::from([("Accept".into(), "application/json".into())]);
    let method = if body.is_some() {
        headers.insert(
            "Content-Type".into(),
            "application/x-www-form-urlencoded".into(),
        );
        HttpMethod::Post
    } else {
        HttpMethod::Get
    };
    exchange(
        http.clone(),
        HttpRequest {
            method,
            url: url.into(),
            headers,
            body: body.map(String::into_bytes),
            allow_redirects: 0,
        },
        op,
        true,
    )
}
pub(super) fn document(r: &HttpResponse) -> Fallible<Value> {
    if r.status != 200 {
        return Err(AdapterError::HttpStatus {
            status: r.status,
            message: "Service declined request".into(),
        });
    }
    if !media(r)?.eq_ignore_ascii_case("application/json") {
        return Err(malformed());
    }
    let v = parse_json(&r.body)?;
    if !v.is_object() {
        return Err(malformed());
    }
    Ok(v)
}
fn contains(v: &Value, item: &str) -> bool {
    v.as_array().is_some_and(|items| {
        (1..=256).contains(&items.len())
            && items.iter().all(|x| {
                x.as_str().is_some_and(|s| {
                    !s.is_empty() && s.len() <= 2048 && !s.chars().any(char::is_control)
                })
            })
            && items.iter().any(|v| v == item)
    })
}
fn metadata_url(challenge: &str, res: &str) -> Fallible<String> {
    let (scheme, attrs) = challenge.split_once(' ').ok_or_else(malformed)?;
    if !scheme.eq_ignore_ascii_case("Bearer") {
        return Err(denied());
    }
    let mut target = None;
    for attr in attrs.split(',') {
        let (k, v) = attr.trim().split_once('=').ok_or_else(malformed)?;
        if k.eq_ignore_ascii_case("resource_metadata") {
            let url = v
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .ok_or_else(malformed)?;
            if origin(url)? != origin(res)? || target.replace(url.to_owned()).is_some() {
                return Err(denied());
            }
        }
    }
    let base = origin(res)?;
    let path = &res[base.len()..];
    Ok(target.unwrap_or_else(|| format!("{base}/.well-known/oauth-protected-resource{path}")))
}
fn endpoint(v: &Value, key: &str, iss: &str) -> Fallible<String> {
    let url = text(v, key)?;
    if origin(url)? != iss {
        return Err(denied());
    }
    Ok(url.into())
}
fn token_value(s: &str) -> bool {
    (8..=4096).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b))
}
impl ServiceReachClient {
    /// The only output to the protected browser is an authorization URL. The
    /// verifier is retained privately; no code or URL is returned to speech.
    #[allow(clippy::too_many_arguments)]
    pub fn begin_connect(
        &mut self,
        slug: &str,
        alias: &str,
        change: Change,
        approval: Approval,
        browser: &dyn OAuthBrowserHandoff,
        c: &CancelToken,
        p: Option<&dyn ProgressSink>,
    ) -> Fallible<AdapterResult<()>> {
        let op = self.auth_run(c, p);
        approval.consume(&self.binding(slug, alias, &json!(change)), c)?;
        let (Change::Connect(scopes) | Change::Reconnect(scopes)) = change else {
            return Err(denied());
        };
        self.pending = None;
        let svc = self.catalog.get(slug)?;
        op.stage("CheckingGrant")?;
        let challenge = auth_req(&self.http, &svc.resource, None, &op)?;
        if challenge.status != 401 {
            return Err(denied());
        }
        let prm = metadata_url(
            challenge
                .headers
                .get("www-authenticate")
                .ok_or_else(malformed)?,
            &svc.resource,
        )?;
        let meta = document(&auth_req(&self.http, &prm, None, &op)?)?;
        if meta["resource"] != svc.resource
            || !contains(&meta["authorization_servers"], &svc.issuer)
            || scopes.iter().any(|s| {
                meta.get("scopes_supported")
                    .is_some_and(|v| !contains(v, s.name()))
            })
        {
            return Err(denied());
        }
        let issuer = document(&auth_req(
            &self.http,
            &format!("{}/.well-known/oauth-authorization-server", svc.issuer),
            None,
            &op,
        )?)?;
        if issuer["issuer"] != svc.issuer
            || !contains(&issuer["code_challenge_methods_supported"], "S256")
        {
            return Err(denied());
        }
        let auth = endpoint(&issuer, "authorization_endpoint", &svc.issuer)?;
        let endpoint = endpoint(&issuer, "token_endpoint", &svc.issuer)?;
        let verifier = nonce()?;
        let challenge = URL.encode(Sha256::digest(verifier.as_bytes()));
        let state = nonce()?;
        let scope = scopes
            .iter()
            .map(|s| s.name())
            .collect::<Vec<_>>()
            .join(" ");
        let query = form(&[
            ("response_type", "code"),
            ("client_id", &svc.client),
            ("redirect_uri", &svc.redirect),
            ("state", &state),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("resource", &svc.resource),
            ("scope", &scope),
        ]);
        op.stage("Authorizing")?;
        if !browser.open(&format!("{auth}?{query}")) {
            return Err(denied());
        }
        op.left()?;
        self.pending = Some(OAuthFlow {
            state,
            verifier,
            expires: (self.clock)().saturating_add(90_000),
            slug: slug.into(),
            alias: alias.into(),
            scopes,
            endpoint,
            turn: c.clone(),
        });
        Ok(result(
            (),
            vec![self.source(slug, alias, "authorize", &meta, vec![])],
            DeliveryOutcome::ReadOnly,
            "Finish signing in in the protected window.".into(),
        ))
    }
    pub fn complete_connect(
        &mut self,
        cb: Callback<'_>,
        c: &CancelToken,
        p: Option<&dyn ProgressSink>,
    ) -> Fallible<AdapterResult<ServiceAccount>> {
        let op = self.auth_run(c, p);
        op.stage("Authorizing")?;
        if !self.pending.as_ref().is_some_and(|f| f.state == cb.state) {
            return Err(denied());
        }
        let f = self.pending.take().ok_or_else(denied)?;
        let svc = self.catalog.get(&f.slug)?;
        f.turn.check()?;
        if f.expires <= (self.clock)()
            || cb.issuer != svc.issuer
            || cb.redirect_uri != svc.redirect
            || cb.code.is_empty()
            || cb.code.len() > 2048
            || cb.code.chars().any(char::is_control)
        {
            return Err(denied());
        }
        let body = form(&[
            ("grant_type", "authorization_code"),
            ("code", cb.code),
            ("client_id", &svc.client),
            ("redirect_uri", &svc.redirect),
            ("code_verifier", &f.verifier),
            ("resource", &svc.resource),
        ]);
        let response = auth_req(&self.http, &f.endpoint, Some(body), &op)?;
        let v = document(&response)?;
        f.turn.check()?;
        op.left()?;
        self.store_tokens(f, &v, None)
    }
    pub fn refresh(
        &mut self,
        slug: &str,
        alias: &str,
        a: Approval,
        c: &CancelToken,
        p: Option<&dyn ProgressSink>,
    ) -> Fallible<AdapterResult<ServiceAccount>> {
        let op = self.auth_run(c, p);
        a.consume(&self.binding(slug, alias, &json!(Change::Refresh)), c)?;
        op.stage("CheckingGrant")?;
        let account = self.account(slug, Some(alias))?;
        if !matches!(
            account.status,
            AccountStatus::Expired | AccountStatus::Active
        ) {
            return Err(denied());
        }
        let svc = self.catalog.get(slug)?;
        let t = self.vault.read(&account.grant_id).ok_or_else(denied)?;
        let refresh = t.refresh.clone().ok_or_else(denied)?;
        if origin(&t.endpoint)? != svc.issuer {
            return Err(denied());
        }
        let body = form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", &refresh),
            ("client_id", &svc.client),
            ("resource", &svc.resource),
        ]);
        let r = auth_req(&self.http, &t.endpoint, Some(body), &op)?;
        if matches!(r.status, 401 | 403)
            || (r.status == 400 && parse_json(&r.body).is_ok_and(|v| v["error"] == "invalid_grant"))
        {
            return Err(self.revoked(&account));
        }
        let v = document(&r)?;
        op.left()?;
        let f = OAuthFlow {
            state: String::new(),
            verifier: String::new(),
            expires: 0,
            slug: slug.into(),
            alias: alias.into(),
            scopes: account.scopes,
            endpoint: t.endpoint.clone(),
            turn: c.clone(),
        };
        self.store_tokens(f, &v, Some(refresh))
    }
    fn store_tokens(
        &mut self,
        f: OAuthFlow,
        v: &Value,
        previous: Option<String>,
    ) -> Fallible<AdapterResult<ServiceAccount>> {
        if !text(v, "token_type")?.eq_ignore_ascii_case("bearer") || v.get("error").is_some() {
            return Err(malformed());
        }
        let access = text(v, "access_token")?;
        let refresh = v
            .get("refresh_token")
            .map(|_| text(v, "refresh_token").map(String::from))
            .transpose()?
            .or(previous);
        if !token_value(access) || refresh.as_deref().is_some_and(|s| !token_value(s)) {
            return Err(malformed());
        }
        let expires = v["expires_in"]
            .as_u64()
            .filter(|n| (1..=31536000).contains(n))
            .ok_or_else(malformed)?;
        let scopes = if v.get("scope").is_some() {
            let mut scopes = vec![];
            for name in text(v, "scope")?.split(' ') {
                let scope = *f
                    .scopes
                    .iter()
                    .find(|s| s.name() == name)
                    .ok_or_else(denied)?;
                if scopes.contains(&scope) {
                    return Err(malformed());
                }
                scopes.push(scope)
            }
            scopes
        } else {
            f.scopes
        };
        let a = ServiceAccount {
            service_slug: f.slug,
            account_alias: f.alias,
            status: AccountStatus::Active,
            scopes,
            grant_id: nonce()?,
            expires_ms: (self.clock)().saturating_add(expires * 1000),
        };
        self.vault.put(
            a.grant_id.clone(),
            Tokens {
                access: access.into(),
                refresh,
                endpoint: f.endpoint,
            },
        );
        if let Some(old) = self
            .store
            .0
            .insert((a.service_slug.clone(), a.account_alias.clone()), a.clone())
        {
            self.vault.remove(&old.grant_id)
        }
        self.changed();
        let source = self.source(
            &a.service_slug,
            &a.account_alias,
            "grant",
            &json!(a),
            vec![],
        );
        Ok(result(
            a,
            vec![source],
            DeliveryOutcome::Verified,
            "The account is connected.".into(),
        ))
    }
}
