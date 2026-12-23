use super::{boundary::*, protocol::VERSION, schema::*, transport::*};
use crate::adapters::core::*;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

#[derive(Clone, Debug, Serialize)]
pub struct AdapterToolDescriptor {
    pub name: String,
    pub description: String,
    pub input_schema: JsonSchemaSpec,
    pub output_schema: Option<JsonSchemaSpec>,
    pub trust: TrustLevel,
    pub allowed_scope: Option<Scope>,
}
pub enum RiskClass {
    Read,
    Confirmed(Approval),
}
pub struct McpClient<T: McpTransport> {
    pub(super) wire: T,
    pub(super) serial: u64,
    pub(super) ready: bool,
    pub(super) epochs: [u64; 3],
    pub(super) tools: BTreeMap<String, AdapterToolDescriptor>,
    pub(super) resources: BTreeSet<String>,
    pub(super) prompts: BTreeMap<String, JsonSchemaSpec>,
    pub(super) tool_sources: Vec<SourceAttribution>,
    server: String,
    display: String,
    session: String,
    grants: BTreeMap<String, Scope>,
    caps: Value,
    clock: fn() -> u64,
    limit: Duration,
}
impl<T: McpTransport> Drop for McpClient<T> {
    fn drop(&mut self) {
        self.wire.close()
    }
}
impl<T: McpTransport> McpClient<T> {
    /// `grants` comes from the desktop's reviewed server policy, never tools/list.
    pub fn new(
        server: &str,
        wire: T,
        grants: impl IntoIterator<Item = (String, Scope)>,
    ) -> Fallible<Self> {
        if !label(server) {
            return Err(denied());
        }
        let mut approved = BTreeMap::new();
        for (k, v) in grants {
            if !label(&k) || approved.len() >= 256 || approved.insert(k, v).is_some() {
                return Err(denied());
            }
        }
        Ok(Self {
            wire,
            tool_sources: vec![],
            serial: 0,
            ready: false,
            epochs: [0; 3],
            tools: BTreeMap::new(),
            resources: BTreeSet::new(),
            prompts: BTreeMap::new(),
            server: server.into(),
            display: String::new(),
            session: nonce()?,
            grants: approved,
            caps: Value::Null,
            clock: millis,
            limit: Duration::from_secs(15),
        })
    }
    pub fn with_clock(mut self, clock: fn() -> u64) -> Self {
        self.clock = clock;
        self
    }
    pub fn with_timeout(mut self, d: Duration) -> Self {
        self.limit = d.min(Duration::from_secs(60));
        self
    }
    fn source(
        &self,
        kind: SourceKind,
        loc: &str,
        raw: &Value,
        flags: Vec<String>,
        index: usize,
    ) -> SourceAttribution {
        SourceAttribution {
            citation_id: format!("M{index}"),
            kind,
            source_id: self.server.clone(),
            display_name: self.display.clone(),
            locator: Some(loc.into()),
            retrieved_at_ms: (self.clock)(),
            content_sha256: digest(raw),
            trust: TrustLevel::UntrustedExternal,
            injection_flags: flags,
        }
    }
    pub fn initialize(
        &mut self,
        c: &CancelToken,
        p: Option<&dyn ProgressSink>,
    ) -> Fallible<AdapterResult<Value>> {
        if self.serial != 0 {
            return Err(denied());
        }
        let op = Run::new("mcp", self.limit.min(Duration::from_secs(10)), c, p);
        op.stage("Connecting")?;
        op.stage("Negotiating")?;
        let mut h=self.rpc("initialize",json!({"protocolVersion":VERSION,"clientInfo":{"name":"BurnOS","version":"2"},"capabilities":{}}),&op)?;
        let flags = sanitize(&mut h, &self.wire.secrets())?;
        let version = text(&h, "protocolVersion")?;
        if !matches!(version, VERSION | "2024-11-05") {
            return Err(malformed());
        }
        let info = &h["serverInfo"];
        self.display = format!(
            "{} {} ({})",
            id(info, "name")?,
            id(info, "version")?,
            self.wire.kind()
        );
        if !h["capabilities"].is_object() {
            return Err(malformed());
        }
        self.caps = h["capabilities"].clone();
        self.wire.protocol(version);
        self.wire.send_bounded(
            &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            op.left()?.min(Duration::from_secs(5)),
            c,
        )?;
        op.stage("Done")?;
        self.ready = true;
        let source = self.source(SourceKind::McpTool, "initialize", &h, flags, 1);
        Ok(result(
            json!({"serverInfo":info,"protocolVersion":version,"capabilities":self.caps}),
            vec![source],
            DeliveryOutcome::ReadOnly,
            format!("{} is connected.", self.server),
        ))
    }
    fn list(
        &mut self,
        index: usize,
        c: &CancelToken,
        p: Option<&dyn ProgressSink>,
    ) -> Fallible<AdapterResult<Vec<Value>>> {
        let (key, kind, stage) = [
            ("tools", SourceKind::McpTool, "ListingTools"),
            ("resources", SourceKind::McpResource, "ListingResources"),
            ("prompts", SourceKind::McpPrompt, "ListingPrompts"),
        ][index]
            .clone();
        if !self.ready || !self.caps[key].is_object() {
            return Err(denied());
        }
        let op = Run::new("mcp", self.limit.min(Duration::from_secs(10)), c, p);
        let epoch = self.epochs[index];
        let mut cursors = BTreeSet::new();
        let mut params = json!({});
        let mut data = vec![];
        let mut sources = vec![];
        let mut names = BTreeSet::new();
        let mut bytes = 0;
        for page in 1..=10 {
            op.update(stage, Some(page), None, stage)?;
            let r = self.rpc(&format!("{key}/list"), params, &op)?;
            if epoch != self.epochs[index] {
                return Err(denied());
            }
            bytes += r.to_string().len();
            if bytes > 4 * FRAME {
                return Err(size(4 * FRAME));
            }
            for raw in r[key].as_array().ok_or_else(malformed)? {
                op.left()?;
                if data.len() >= 256 {
                    return Err(denied());
                }
                let mut item = raw.clone();
                let flags = sanitize(&mut item, &self.wire.secrets())?;
                let loc = if index == 1 {
                    resource_metadata(&item)?
                } else {
                    id(&item, "name")?
                };
                if !names.insert(loc.to_owned())
                    || item
                        .get("description")
                        .is_some_and(|v| v.as_str().is_none_or(|s| s.len() > 4096))
                {
                    return Err(malformed());
                }
                sources.push(self.source(kind.clone(), loc, raw, flags, sources.len() + 1));
                data.push(item);
            }
            let Some(cursor) = r.get("nextCursor") else {
                op.stage("Done")?;
                return Ok(result(
                    data,
                    sources,
                    DeliveryOutcome::ReadOnly,
                    format!("{} returned {} {key}.", self.server, names.len()),
                ));
            };
            let cursor = cursor
                .as_str()
                .filter(|s| (1..=1024).contains(&s.len()))
                .ok_or_else(malformed)?;
            if !cursors.insert(cursor.to_owned()) {
                return Err(malformed());
            }
            params = json!({"cursor":cursor});
        }
        Err(denied())
    }
    pub fn list_tools(
        &mut self,
        c: &CancelToken,
        p: Option<&dyn ProgressSink>,
    ) -> Fallible<AdapterResult<Vec<AdapterToolDescriptor>>> {
        self.tools.clear();
        self.tool_sources.clear();
        self.epochs[0] += 1;
        let l = self.list(0, c, p)?;
        let mut data = Vec::new();
        for v in &l.data {
            c.check()?;
            let name = id(v, "name")?.to_owned();
            data.push(AdapterToolDescriptor {
                allowed_scope: self.grants.get(&name).copied(),
                name,
                description: v["description"].as_str().unwrap_or("").into(),
                input_schema: JsonSchemaSpec::parse(&v["inputSchema"])?,
                output_schema: v
                    .get("outputSchema")
                    .map(JsonSchemaSpec::parse)
                    .transpose()?,
                trust: TrustLevel::UntrustedExternal,
            })
        }
        self.tools = data.iter().map(|d| (d.name.clone(), d.clone())).collect();
        self.tool_sources = l.sources.clone();
        let mut result = result(data, l.sources, l.outcome, l.spoken.headline);
        result.spoken.follow_up_hint = Some("Say show tools or check source.".into());
        Ok(result)
    }
    /// One-based detail pages preserve the original discovery order and citations.
    /// The caller still has to perform a fresh review before any mutation.
    pub fn tool_page(&self, page: usize) -> Fallible<AdapterResult<Vec<AdapterToolDescriptor>>> {
        let start = page
            .checked_sub(1)
            .and_then(|p| p.checked_mul(4))
            .ok_or_else(denied)?;
        let first = self.tool_sources.first().ok_or_else(denied)?;
        if !self.ready
            || self.tools.len() != self.tool_sources.len()
            || start >= self.tools.len()
            || !(first.retrieved_at_ms..first.retrieved_at_ms.saturating_add(90_000))
                .contains(&(self.clock)())
        {
            return Err(denied());
        }
        let end = (start + 4).min(self.tools.len());
        let sources = self.tool_sources[start..end].to_vec();
        let items = sources
            .iter()
            .map(|s| {
                self.tools
                    .get(s.locator.as_ref().ok_or_else(denied)?)
                    .cloned()
                    .ok_or_else(denied)
            })
            .collect::<Fallible<Vec<_>>>()?;
        let mut page = result(
            items,
            sources,
            DeliveryOutcome::ReadOnly,
            format!(
                "Showing tools {} through {} of {}.",
                start + 1,
                end,
                self.tools.len()
            ),
        );
        if end < self.tools.len() {
            page.truncated = true;
            page.spoken.follow_up_hint = Some("Say next page or describe a tool.".into())
        }
        Ok(page)
    }
    fn binding(&self, name: &str, args: &Value) -> Fallible<String> {
        let tool = self
            .tools
            .get(name)
            .filter(|_| self.ready)
            .ok_or_else(denied)?;
        validate_arguments(&tool.input_schema, args)?;
        Ok(digest(&json!([
            self.session,
            self.epochs[0],
            self.server,
            name,
            args
        ])))
    }
    /// Call only after the user approves this exact server, tool and argument preview.
    pub fn confirm_tool(&self, name: &str, args: &Value, c: &CancelToken) -> Fallible<Approval> {
        Approval::issue(self.binding(name, args)?, c)
    }
    pub fn call_tool(
        &mut self,
        name: &str,
        args: Value,
        risk: RiskClass,
        c: &CancelToken,
        p: Option<&dyn ProgressSink>,
    ) -> Fallible<AdapterResult<Value>> {
        let op = Run::new("mcp", self.limit, c, p);
        op.stage("ValidatingArgs")?;
        let binding = self.binding(name, &args)?;
        let tool = &self.tools[name];
        let output = tool.output_schema.clone();
        let write = match (tool.allowed_scope, risk) {
            (Some(Scope::Read), RiskClass::Read) => false,
            (Some(Scope::Write | Scope::Admin), RiskClass::Confirmed(a)) => {
                a.consume(&binding, c)?;
                true
            }
            _ => return Err(denied()),
        };
        op.stage("Invoking")?;
        let r = (|| {
            let mut v = self.rpc("tools/call", json!({"name":name,"arguments":args}), &op)?;
            op.stage("Sanitizing")?;
            let failed = v
                .get("isError")
                .map(|v| v.as_bool().ok_or_else(malformed))
                .transpose()?
                .unwrap_or(false);
            if let Some(obj) = v.get("structuredContent")
                && !obj.is_object()
            {
                return Err(malformed());
            }
            if !failed && let Some(schema) = output {
                validate_arguments(&schema, &v["structuredContent"])?
            }
            for block in blocks(&v, "content")? {
                check_block(block)?
            }
            let hash = digest(&v);
            let flags = sanitize(&mut v, &self.wire.secrets())?;
            op.left()?;
            let mut source = self.source(SourceKind::McpTool, name, &v, flags, 1);
            source.content_sha256 = hash;
            let (outcome, say) = if failed {
                (DeliveryOutcome::Failed, "The tool reported an error.")
            } else if write {
                (
                    DeliveryOutcome::Verified,
                    "The server confirmed the action.",
                )
            } else {
                (DeliveryOutcome::ReadOnly, "The tool returned a result.")
            };
            Ok(result(v, vec![source], outcome, say.into()))
        })();
        match r {
            Err(_) if write => Ok(result(
                Value::Null,
                vec![self.source(SourceKind::McpTool, name, &Value::Null, vec![], 1)],
                DeliveryOutcome::Unknown,
                "I couldn't verify the action. Check before trying again.".into(),
            )),
            other => other,
        }
    }
}
fn blocks<'a>(v: &'a Value, k: &str) -> Fallible<&'a Vec<Value>> {
    let a = v[k].as_array().ok_or_else(malformed)?;
    if a.len() > 16 || v.to_string().len() > 512 * 1024 {
        return Err(size(512 * 1024));
    }
    Ok(a)
}
fn resource_uri(v: &Value) -> Fallible<&str> {
    let s = text(v, "uri")?; // Resource identifiers are inert handles, never URLs to open or fetch.
    if s.len() > 2048
        || iri_string::types::UriAbsoluteStr::new(s).is_err()
        || s.contains(['@', '?'])
        || matches!(
            s.split(':')
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase()
                .as_str(),
            "javascript" | "data" | "vbscript" | "blob"
        )
    {
        return Err(malformed());
    }
    Ok(s)
}
fn resource_metadata(v: &Value) -> Fallible<&str> {
    let name = text(v, "name")?;
    if name.len() > 256
        || name.chars().any(char::is_control)
        || v.get("size").is_some_and(|s| s.as_u64().is_none())
    {
        return Err(malformed());
    }
    if let Some(mime) = v.get("mimeType")
        && !matches!(
            mime.as_str(),
            Some("text/plain" | "text/markdown" | "application/json" | "application/pdf")
        )
    {
        return Err(AdapterError::UnsupportedContent {
            reason: "Unsupported resource format".into(),
        });
    }
    resource_uri(v)
}
fn check_block(v: &Value) -> Fallible<()> {
    match text(v, "type")? {
        "text" if v["text"].is_string() => Ok(()),
        "resource_link" => resource_metadata(v).map(|_| ()),
        "resource" => check_resource(&v["resource"]),
        _ => Err(malformed()),
    }
}
fn check_resource(v: &Value) -> Fallible<()> {
    use base64::prelude::{BASE64_STANDARD, Engine};
    resource_uri(v)?;
    match (
        v.get("mimeType").map(|_| text(v, "mimeType")).transpose()?,
        v.get("text"),
        v.get("blob"),
    ) {
        (
            None | Some("text/plain" | "text/markdown" | "application/json"),
            Some(Value::String(_)),
            None,
        ) => Ok(()),
        (Some("application/pdf"), None, Some(Value::String(b)))
            if BASE64_STANDARD.decode(b).is_ok() =>
        {
            Ok(())
        }
        _ => Err(AdapterError::UnsupportedContent {
            reason: "Unsupported resource format".into(),
        }),
    }
}
impl<T: McpTransport> McpClient<T> {
    pub fn list_resources(
        &mut self,
        c: &CancelToken,
        p: Option<&dyn ProgressSink>,
    ) -> Fallible<AdapterResult<Vec<Value>>> {
        self.resources.clear();
        let l = self.list(1, c, p)?;
        self.resources = l
            .data
            .iter()
            .map(|v| resource_uri(v).map(str::to_owned))
            .collect::<Fallible<_>>()?;
        Ok(l)
    }
    pub fn list_prompts(
        &mut self,
        c: &CancelToken,
        p: Option<&dyn ProgressSink>,
    ) -> Fallible<AdapterResult<Vec<Value>>> {
        self.prompts.clear();
        let l = self.list(2, c, p)?;
        let mut schemas = BTreeMap::new();
        for item in &l.data {
            let mut s = json!({"type":"object","properties":{},"required":[]});
            if let Some(args) = item.get("arguments") {
                for arg in args
                    .as_array()
                    .filter(|a| a.len() <= 64)
                    .ok_or_else(malformed)?
                {
                    let key = id(arg, "name")?;
                    if s["properties"].get(key).is_some() {
                        return Err(malformed());
                    }
                    s["properties"][key] = json!({"type":"string","maxLength":4096});
                    if arg
                        .get("required")
                        .map(|x| x.as_bool().ok_or_else(malformed))
                        .transpose()?
                        .unwrap_or(false)
                    {
                        s["required"].as_array_mut().unwrap().push(json!(key))
                    }
                }
            }
            schemas.insert(id(item, "name")?.to_owned(), JsonSchemaSpec::parse(&s)?);
        }
        self.prompts = schemas;
        Ok(l)
    }
    pub fn read_resource(
        &mut self,
        uri: &str,
        c: &CancelToken,
        p: Option<&dyn ProgressSink>,
    ) -> Fallible<AdapterResult<Value>> {
        if !self.ready || !self.resources.contains(uri) {
            return Err(denied());
        }
        let op = Run::new("mcp", self.limit, c, p);
        op.stage("Invoking")?;
        let r = self.rpc("resources/read", json!({"uri":uri}), &op)?;
        let items = blocks(&r, "contents")?;
        if items.is_empty() {
            return Err(malformed());
        }
        for v in items {
            check_resource(v)?;
            if v["uri"] != uri {
                return Err(malformed());
            }
        }
        self.read_result(SourceKind::McpResource, uri, r, &op)
    }
    pub fn get_prompt(
        &mut self,
        name: &str,
        args: Value,
        c: &CancelToken,
        p: Option<&dyn ProgressSink>,
    ) -> Fallible<AdapterResult<Value>> {
        let op = Run::new("mcp", self.limit, c, p);
        op.stage("ValidatingArgs")?;
        validate_arguments(
            self.prompts
                .get(name)
                .filter(|_| self.ready)
                .ok_or_else(denied)?,
            &args,
        )?;
        op.stage("Invoking")?;
        let r = self.rpc("prompts/get", json!({"name":name,"arguments":args}), &op)?;
        let messages = blocks(&r, "messages")?;
        if messages.is_empty() {
            return Err(malformed());
        }
        for m in messages {
            if !matches!(text(m, "role")?, "user" | "assistant") {
                return Err(malformed());
            }
            check_block(&m["content"])?;
        }
        self.read_result(SourceKind::McpPrompt, name, r, &op)
    }
    fn read_result(
        &self,
        kind: SourceKind,
        loc: &str,
        mut v: Value,
        op: &Run,
    ) -> Fallible<AdapterResult<Value>> {
        op.stage("Sanitizing")?;
        let mut source = self.source(kind, loc, &v, vec![], 1);
        source.injection_flags = sanitize(&mut v, &self.wire.secrets())?;
        op.left()?;
        Ok(result(
            v,
            vec![source],
            DeliveryOutcome::ReadOnly,
            "The server returned a result.".into(),
        ))
    }
}
