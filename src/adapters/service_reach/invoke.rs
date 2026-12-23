use super::*;
/// Neither scope, account credentials, endpoint, nor a confirmation flag is
/// accepted from the remote tool/model. The trusted host supplies a capability.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceCallRequest {
    pub service_slug: String,
    pub account_alias: Option<String>,
    pub operation: String,
    pub arguments: Value,
    #[serde(skip)]
    pub approval: Option<Approval>,
}
impl ServiceReachClient {
    fn resolve(&self, req: &ServiceCallRequest) -> Fallible<(ServiceAccount, &Operation, String)> {
        if !label(&req.operation) || !label(&req.service_slug) {
            return Err(denied());
        }
        let a = self.account(&req.service_slug, req.account_alias.as_deref())?;
        match a.status {
            AccountStatus::Revoked => {
                return Err(AdapterError::GrantRevoked {
                    service: a.service_slug,
                    account: a.account_alias,
                });
            }
            AccountStatus::Active => (),
            _ => {
                return Err(AdapterError::AuthRequired {
                    service: a.service_slug,
                    challenge: None,
                });
            }
        }
        let op = self
            .catalog
            .get(&req.service_slug)?
            .ops
            .get(&req.operation)
            .ok_or_else(denied)?;
        if !a.scopes.contains(&op.scope) {
            return Err(AdapterError::ScopeDenied {
                required: op.scope.name().into(),
                granted: a
                    .scopes
                    .iter()
                    .map(|s| s.name())
                    .collect::<Vec<_>>()
                    .join(" "),
            });
        }
        validate_arguments(&op.input, &req.arguments)?;
        let binding = self.binding(
            &a.service_slug,
            &a.account_alias,
            &json!([a.grant_id, op.name, op.scope, req.arguments]),
        );
        Ok((a, op, binding))
    }
    /// Only after the spoken review of account, operation and exact arguments.
    pub fn confirm_call(&self, req: &ServiceCallRequest, c: &CancelToken) -> Fallible<Approval> {
        let (_, op, b) = self.resolve(req)?;
        if op.scope == Scope::Read {
            return Err(denied());
        }
        Approval::issue(b, c)
    }
    pub fn invoke(
        &mut self,
        req: ServiceCallRequest,
        c: &CancelToken,
        p: Option<&dyn ProgressSink>,
    ) -> Fallible<AdapterResult<Value>> {
        let run = Run::new("service", self.limit, c, p);
        run.stage("CheckingGrant")?;
        let (a, op, binding) = self.resolve(&req)?;
        let write = op.scope != Scope::Read;
        let key = if write {
            req.approval.ok_or_else(denied)?.consume(&binding, c)?
        } else {
            nonce()?
        };
        let tokens = self.vault.read(&a.grant_id).ok_or_else(denied)?;
        let mut headers = BTreeMap::from([
            ("Content-Type".into(), "application/json".into()),
            ("Accept".into(), "application/json".into()),
            ("Authorization".into(), format!("Bearer {}", tokens.access)),
            ("X-Request-Id".into(), key.clone()),
        ]);
        if write {
            headers.insert("Idempotency-Key".into(), key.clone());
        }
        let loc = format!("{} / {} / {}", op.name, op.scope.name(), key);
        let body = json!({"operation":op.name,"arguments":req.arguments,"request_id":key})
            .to_string()
            .into_bytes();
        if body.len() > 1024 * 1024 {
            return Err(size(1024 * 1024));
        }
        let http = HttpRequest {
            method: HttpMethod::Post,
            url: self.catalog.get(&a.service_slug)?.resource.clone(),
            headers,
            body: Some(body),
            allow_redirects: 0,
        };
        run.stage("CallingService")?;
        let response = exchange(self.http.clone(), http, &run, false);
        if matches!(&response,Ok(r) if matches!(r.status,401|403)) {
            return Err(self.revoked(&a));
        }
        let answer = (|| {
            let r = response?;
            run.stage("VerifyingOutcome")?;
            let mut v = document(&r)?;
            if v.as_object().is_none_or(|m| {
                m.keys()
                    .any(|k| !matches!(k.as_str(), "data" | "request_id" | "verified"))
            }) || v.get("verified").is_some_and(|v| !v.is_boolean())
                || v.get("request_id").is_some_and(|id| id != &key)
                || write && (v["verified"] != true || v["request_id"] != key)
            {
                return Err(malformed());
            }
            validate_arguments(&op.output, &v["data"])?;
            let mut src = self.source(&a.service_slug, &a.account_alias, &loc, &v["data"], vec![]);
            // A compromised service can reflect a different account's secret.
            let mut secrets = Vec::new();
            for account in self.store.0.values() {
                if let Some(t) = self.vault.read(&account.grant_id) {
                    secrets.push(t.access.as_str());
                    secrets.extend(t.refresh.as_deref());
                }
            }
            src.injection_flags = sanitize(&mut v["data"], &secrets)?;
            run.left()?;
            let (delivery, say) = if write {
                (
                    DeliveryOutcome::Verified,
                    "The service confirmed the action.",
                )
            } else {
                (DeliveryOutcome::ReadOnly, "The service returned a result.")
            };
            Ok(result(v["data"].take(), vec![src], delivery, say.into()))
        })();
        match answer {
            Err(_) if write => Ok(result(
                Value::Null,
                vec![self.source(
                    &a.service_slug,
                    &a.account_alias,
                    &loc,
                    &Value::Null,
                    vec![],
                )],
                DeliveryOutcome::Unknown,
                "I couldn't verify delivery. Check before trying again.".into(),
            )),
            other => other,
        }
    }
}
