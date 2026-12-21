//! BurnOS owns short-term conversation and task state. Only this module talks
//! to Mnemosyne. The packaged server owns its store and all derived records.
//! No model, transcript or imported memory selects the executable or identity.
use crate::{
    Result,
    mcp::Connection,
    store,
    tools::{clip, normal},
};
use base64::prelude::{BASE64_URL_SAFE_NO_PAD as URL, Engine};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    time::Duration,
};

mod answers;
mod context;
mod remove;
pub use answers::Quotation;
mod revision;
mod voice;
pub(crate) use voice::Choice;
pub use voice::Setting;
pub mod skills;
pub(crate) use context::{contains_topic, pertinent};
pub use revision::Revision;

pub const REVISION: &str = "89d3488b22d0da992f6bfe1bd6d0008e19b68592";
pub const VERSION: &str = "1.7.0+89d3488b";
const TENANT: &str = "burnos";
const OWNER: &str = "owner";
const REQUIRED: &[&str] = &[
    "capture",
    "supersede",
    "get",
    "observe_turn",
    "search",
    "list_memories",
    "forget_matching",
    "forget",
    "profile_context",
    "profile_record_explicit",
    "skill_search",
    "skill_get",
    "framework_import",
    "skill_forget",
    "skill_outcome",
];

#[derive(Debug, Clone)]
pub struct Hit {
    pub id: String,
    pub text: String,
    pub created_at: String,
    pub kind: Origin,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    User,
    Preference,
    Proposal,
}
impl Hit {
    pub fn source(&self) -> String {
        let date = self.created_at.chars().take(10).collect::<String>();
        let actor = match self.kind {
            Origin::User => "You",
            Origin::Preference => "Your preference",
            Origin::Proposal => "Approved assistant suggestion",
        };
        format!(
            "{actor}, {date}. Source {}",
            self.id.chars().take(12).collect::<String>()
        )
    }
}

#[derive(Debug, Clone)]
pub struct Erasure {
    pub query: String,
    pub count: u64,
    token: String,
    pub examples: Vec<String>,
}

pub enum Operation {
    Status,
    Skills(skills::Request),
    Remember(String),
    Reviewed(String),
    Recall(String),
    Personal(String),
    EarlierAnswer(String),
    Conversation {
        query: String,
        session: String,
    },
    Recent,
    Preferences,
    VoicePreference(Setting),
    VoicePreferences,
    Proposals,
    Preview(String),
    Erase(Erasure),
    EraseOne(Hit),
    Revise(Revision),
    Verify(Hit),
    Observe {
        session: String,
        id: String,
        mentioned_at: String,
        request: String,
        answer: String,
    },
}

#[derive(Debug)]
pub enum Reply {
    Skills(skills::Response),
    Ready {
        tools: usize,
    },
    Saved(String),
    CurrentChoice(Hit),
    ChangeChoice(Revision),
    VoicePreference(Setting, Option<Hit>),
    Revised {
        prior: Hit,
        current: Hit,
        active: bool,
    },
    Preference {
        cid: String,
        active: bool,
    },
    Hits(Vec<Hit>),
    EarlierAnswer(Option<Quotation>),
    Verified(Hit),
    Review(Erasure),
    Removed {
        prior: Hit,
        verified: bool,
    },
    Erased {
        query: String,
        count: u64,
        sources: Vec<String>,
    },
    Observed {
        working: usize,
    },
}
pub type Ticket = Receiver<Result<Reply>>;

struct Packet {
    op: Operation,
    reply: SyncSender<Result<Reply>>,
    cancel: Option<Arc<AtomicBool>>,
}

pub struct Client {
    send: Option<SyncSender<Packet>>,
    stopped: Receiver<()>,
}

impl Client {
    pub fn start(dir: PathBuf, store: PathBuf) -> Self {
        Self::connect(dir, store, true)
    }
    pub(crate) fn connect(dir: PathBuf, store: PathBuf, warm: bool) -> Self {
        let (tx, rx) = mpsc::sync_channel::<Packet>(24);
        let (done, stopped) = mpsc::channel();
        std::thread::spawn(move || {
            let mut engine = warm.then(|| Server::open(&dir, &store).ok()).flatten();
            while let Ok(packet) = rx.recv() {
                if packet
                    .cancel
                    .as_ref()
                    .is_some_and(|c| c.load(Ordering::Acquire))
                {
                    continue;
                }
                let answer = (|| {
                    if engine.is_none() {
                        engine = Some(Server::open(&dir, &store)?);
                    }
                    engine
                        .as_mut()
                        .ok_or("Memory is unavailable")?
                        .apply(packet.op)
                })();
                // A local validation failure or a matching, well-framed
                // rejection doesn't strand an RPC. Keep the warm service.
                // Never replay an operation here, even after a timeout.
                if engine.as_ref().is_some_and(|s| !s.connection.reusable()) {
                    engine = None;
                }
                let _ = packet.reply.send(answer);
            }
            drop(engine);
            let _ = done.send(());
        });
        Self {
            send: Some(tx),
            stopped,
        }
    }
    pub fn submit(&self, op: Operation, cancel: Option<Arc<AtomicBool>>) -> Result<Ticket> {
        let (reply, result) = mpsc::sync_channel(1);
        self.send
            .as_ref()
            .ok_or("Memory stopped")?
            .try_send(Packet { op, reply, cancel })
            .map_err(|_| "Memory is busy. Say memory status or try again.")?;
        Ok(result)
    }
    pub fn request(&self, op: Operation) -> Result<Ticket> {
        self.submit(op, None)
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.send.take();
        // Close stdio after the worker has flushed already accepted captures.
        // A hung service cannot keep the desktop application alive forever.
        let _ = self.stopped.recv_timeout(Duration::from_secs(3));
    }
}

struct Server {
    root: PathBuf,
    connection: Connection,
    tools: usize,
    tenant: String,
    owner: String,
    key: Hmac<Sha256>,
}

fn string<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Invalid memory response".into())
}

fn id(value: &Value, key: &str) -> Result<String> {
    let s = string(value, key)?;
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Invalid memory identifier".into());
    }
    Ok(s.to_owned())
}

/// Original desktop ledgers kept timestamps and a speaker prefix *inside*
/// content. Accept only the exact old envelope after checking the real actor
/// and trust tier. Labels never establish authorship or change the citation.
fn legacy_content(text: &str) -> Option<&str> {
    const STAMP: &[u8] = b"[0000-00-00 00:00:00] ";
    if let Some(header) = text.as_bytes().get(..STAMP.len())
        && header.iter().zip(STAMP).all(|(a, b)| {
            if *b == b'0' {
                a.is_ascii_digit()
            } else {
                a == b
            }
        })
    {
        return Some(&text[STAMP.len()..]);
    }
    None
}
fn legacy_user_words(text: &str) -> Option<&str> {
    if let Some(body) = legacy_content(text) {
        if body.starts_with("Burnos: ") || body.starts_with("Remembered: ") {
            return None;
        }
        return Some(body.strip_prefix("User: ").unwrap_or(text).trim());
    }
    Some(text)
}

fn identity_matches(value: &Value) -> bool {
    value.is_object()
        && value.get("tenant_id").is_none_or(|v| v == TENANT)
        && value.get("user_id").is_none_or(|v| v == OWNER)
}

// Lean search results omit tenant/branch, and list_memories omits
// sensitivity. Both calls are scoped by the host and pinned to main.
// Reject contradictory scope metadata or unknown sensitivity when sent.
fn scope_matches(value: &Value) -> bool {
    identity_matches(value)
        && value.get("branch").is_none_or(|v| v == "main")
        && value
            .get("sensitivity")
            .is_none_or(|n| n.as_u64() == Some(0))
        && value.get("erased").is_none_or(|v| v == false)
        && value.get("privacy").is_none_or(|privacy| {
            privacy.is_object()
                && privacy.get("redacted").is_none_or(|v| v == false)
                && privacy
                    .get("access_decision")
                    .is_none_or(|v| v == "allowed")
        })
}

fn record_scope_matches(item: &Value) -> bool {
    scope_matches(item) && item.get("metadata").is_none_or(scope_matches)
}

fn preview_examples(data: &Value) -> Result<Vec<String>> {
    let matches = data["matches"].as_array().ok_or("Missing memory matches")?;
    // Erasure spans branches. Check ownership across the whole response
    // before showing any examples or accepting its confirmation token.
    if !identity_matches(data)
        || matches.iter().any(|m| {
            !identity_matches(m) || m.get("metadata").is_some_and(|v| !identity_matches(v))
        })
    {
        return Err("Unable to verify the memory owner.".into());
    }
    Ok(matches
        .iter()
        .filter(|m| record_scope_matches(m))
        .filter_map(|m| m["snippet"].as_str())
        .filter(|s| !crate::privacy::sensitive(s))
        .take(3)
        .map(|s| clip(s, 120))
        .collect())
}

fn hit(item: &Value, recent: bool) -> Option<Hit> {
    let metadata = if recent { item } else { item.get("metadata")? };
    let tier = item["trust_tier"].as_u64()?;
    let proposal = recent
        && tier == 2
        && metadata["actor"] == "assistant"
        && metadata["source_type"] == "burnos_approved_proposal";
    if !proposal && (tier > 1 || metadata["actor"] != "user")
        || (!recent && item["kind"] != "evidence")
        || !record_scope_matches(item)
    {
        return None;
    }
    let cid = id(item, if recent { "cid" } else { "id" }).ok()?;
    if !recent && !item["provenance"].as_array()?.iter().any(|v| *v == cid) {
        return None;
    }
    let raw = string(item, "text").ok()?.trim();
    let text = if metadata["source_type"] == "conversation" && !proposal {
        legacy_user_words(raw)?
    } else {
        raw
    };
    if text.is_empty() || crate::privacy::sensitive(text) {
        return None;
    }
    let created_at = string(metadata, "created_at")
        .unwrap_or("undated")
        .to_owned();
    Some(Hit {
        id: cid,
        text: clip(text, 512),
        created_at,
        kind: if proposal {
            Origin::Proposal
        } else {
            Origin::User
        },
    })
}

fn read_hits(data: Value, recent: bool) -> Result<Reply> {
    collect_hits(data, recent, Origin::User)
}
fn collect_hits(data: Value, recent: bool, kind: Origin) -> Result<Reply> {
    if !recent && data["abstained"] != false {
        return Ok(Reply::Hits(vec![]));
    }
    let items = data[if recent { "items" } else { "hits" }]
        .as_array()
        .ok_or("Memory results unavailable")?;
    let mut hits = Vec::<Hit>::new();
    for record in items {
        if let Some(hit) = hit(record, recent)
            && hit.kind == kind
            && (!recent || kind != Origin::User || crate::harness::is_statement(&hit.text))
            && !hits.iter().any(|h| h.id == hit.id || h.text == hit.text)
        {
            hits.push(hit);
            if hits.len() == 8 {
                break;
            }
        }
    }
    Ok(Reply::Hits(hits))
}

fn preference(v: &Value, tenant: &str, owner: &str) -> Option<Hit> {
    if v["tenant_id"] != tenant
        || v["user_id"] != owner
        || v["status"] != "active"
        || v["kind"] != "explicit_preference"
        || !v["valid_to"].is_null()
    {
        return None;
    }
    // A preference must have readable, user-supplied evidence. Never promote
    // inferred profile entries or policy instructions into user statements.
    let [entry] = v["source_evidence_cids"].as_array()?.as_slice() else {
        return None;
    };
    let cid = entry.as_str()?;
    if cid.len() != 64 || !cid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let text = string(v, "statement").ok()?;
    // Original desktop clients marked model-formatted orders with this
    // prefix. Only the two local, typed settings may cross that boundary.
    let text = if let Some(words) = text.strip_prefix("Standing instruction: ") {
        Choice::parse(words)?;
        words
    } else if normal(text).starts_with("standing instruction") {
        return None;
    } else {
        text
    };
    if crate::privacy::sensitive(text) {
        return None;
    }
    Some(Hit {
        id: cid.into(),
        text: clip(text, 240),
        created_at: string(v, "valid_from").ok()?.into(),
        kind: Origin::Preference,
    })
}

impl Server {
    fn preferences(&mut self) -> Result<Vec<Hit>> {
        let packet = self.invoke("profile_context", json!({}))?;
        let entries = packet["authoritative"]
            .as_array()
            .ok_or("Missing preference list")?;
        let mut visible = entries
            .iter()
            .filter_map(|p| preference(p, &self.tenant, &self.owner))
            .collect::<Vec<_>>();
        visible.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        self.source_choices(visible)
    }
    fn open(dir: &Path, root: &Path) -> Result<Self> {
        store::private_dir(root)?;
        let root = root.canonicalize()?;
        let dir = dir.canonicalize()?;
        let executable = if cfg!(windows) {
            "python.exe"
        } else {
            "bin/python3.14"
        };
        let binary = dir.join(executable);
        if !binary.is_file() || !binary.canonicalize()?.starts_with(&dir) {
            return Err("Memory runtime unavailable".into());
        }
        // A different key for each private child. The service requires a
        // signed session on every call, including reads. Never write the key
        // to a file, transcript, process argument or inherited environment.
        let mut seed = [0u8; 32];
        getrandom::fill(&mut seed).map_err(|_| "Cannot initialize a memory session")?;
        let secret = URL.encode(seed);
        let key = Hmac::<Sha256>::new_from_slice(secret.as_bytes())
            .map_err(|_| "Invalid memory session")?;
        let mut command = Command::new(binary);
        command
            .env_clear()
            .env("MNEMOSYNE_MCP_SESSION_SECRET", secret)
            .current_dir(&root)
            .args([
                "-I",
                "-B",
                "-X",
                "utf8",
                "-m",
                "mnemosyne.mcp_server",
                "--require-session",
                "--backend",
                "sqlite",
                "--store",
            ])
            .arg(&root);
        // Do not inherit provider credentials or Python search paths. CPython
        // runs in isolated mode and cannot import from the conversation folder.
        for key in [
            "SYSTEMROOT",
            "WINDIR",
            "TMPDIR",
            "TEMP",
            "TMP",
            "LANG",
            "TZ",
        ] {
            if let Some(v) = std::env::var_os(key) {
                command.env(key, v);
            }
        }
        command.env("HOME", &root).env("USERPROFILE", &root);
        let mut connection = Connection::launch(&mut command)?;
        if connection.name != "mnemosyne-memory" || connection.version != VERSION {
            return Err("Memory version mismatch. Check the BurnOS installation.".into());
        }
        let listing = connection.rpc("tools/list", json!({}), Duration::from_secs(6))?;
        let tools = listing["tools"]
            .as_array()
            .ok_or("Memory tools unavailable")?;
        if !REQUIRED
            .iter()
            .all(|name| tools.iter().any(|tool| tool["name"] == *name))
        {
            return Err("The memory service is missing required tools".into());
        }
        Ok(Self {
            root,
            connection,
            tools: tools.len(),
            tenant: TENANT.into(),
            owner: OWNER.into(),
            key,
        })
    }
    fn invoke(&mut self, name: &str, mut args: Value) -> Result<Value> {
        // The skill catalog is local to this single-owner service. These
        // three methods accept signed identity but no tenant arguments.
        if !matches!(name, "skill_search" | "skill_get" | "skill_forget") {
            args["tenant_id"] = json!(self.tenant);
            args["user_id"] = json!(self.owner);
        }
        let (role, tier) = match name {
            "get" | "search" | "list_memories" | "profile_context" | "working_query" => {
                ("reader", 1)
            }
            "capture" if args["actor"] == "assistant" => ("agent", 2),
            // Only the direct "remember" path carries user-authored words.
            // A model suggestion stays at 2 even after explicit approval.
            "capture" if args["actor"] == "user" && args["fresh_user_statement"] == true => {
                ("agent", 0)
            }
            "profile_record_explicit" => ("agent", 0),
            "supersede" if args["actor"] == "user" => ("agent", 0),
            "skill_search" | "skill_get" => ("reader", 1),
            "observe_turn" | "skill_outcome" => ("agent", 1),
            // Only typed user-confirmed changes reach these two operations.
            // Paths are generated by the host in its private directory.
            "framework_import" | "skill_forget" => ("operator", 0),
            "forget_matching" | "forget" => ("consolidator", 0),
            _ => return Err("Unsupported memory operation".into()),
        };
        let session = args["session_id"].as_str().unwrap_or("voice");
        let claims = json!({"tenant_id":self.tenant,"user_id":self.owner,"role":role,
            "agent_id":"burnos","session_id":session,"source_trust_tier":tier,"exp":store::now()+60});
        let payload = URL.encode(serde_json::to_vec(&claims)?);
        let mut mac = self.key.clone();
        mac.update(payload.as_bytes());
        let signature = URL.encode(mac.finalize().into_bytes());
        args["session_token"] = json!(format!("{payload}.{signature}"));
        self.connection.call(name, args)
    }
    fn apply(&mut self, operation: Operation) -> Result<Reply> {
        let reviewed = matches!(operation, Operation::Reviewed(_));
        let personal = matches!(operation, Operation::Personal(_));
        let session = match &operation {
            Operation::Conversation { session, .. } => Some(session.clone()),
            _ => None,
        };
        match operation {
            Operation::EarlierAnswer(topic) => {
                self.earlier_answer(&topic).map(Reply::EarlierAnswer)
            }
            Operation::Skills(call) => self.skill_operation(call).map(Reply::Skills),
            Operation::Status => {
                self.invoke("list_memories", json!({"limit":1}))?;
                Ok(Reply::Ready { tools: self.tools })
            }
            Operation::Remember(text) | Operation::Reviewed(text) => {
                if text.trim().is_empty() || text.len() > 2048 || crate::privacy::sensitive(&text) {
                    return Err("Use a short, non-sensitive fact".into());
                }
                if !reviewed && let Some(answer) = self.check_replacement(&text)? {
                    return Ok(answer);
                }
                let actor = if reviewed { "assistant" } else { "user" };
                let source = if reviewed {
                    "burnos_approved_proposal"
                } else {
                    "conversation"
                };
                let kind = if reviewed {
                    "approved_proposal"
                } else {
                    "explicit"
                };
                let data=self.invoke("capture", json!({
                    "content":text,"actor":actor,"source_type":source,
                    "source_identity":"burnos","fresh_user_statement":!reviewed,
                    "session_id":"voice","metadata":{"kind":kind,"app":"BurnOS","channel":"voice"}
                }))?;
                if data["created"] != true && data["idempotent"] != true {
                    return Err("Memory did not confirm the save".into());
                }
                let cid = id(&data, "cid")?;
                if !reviewed && voice::explicit(&text) {
                    let active = self.set_preference(&cid, &text).unwrap_or(false);
                    return Ok(Reply::Preference { cid, active });
                }
                Ok(Reply::Saved(cid))
            }
            Operation::Revise(change) => self.revise(change),
            Operation::Verify(prior) => self.verify_statement(prior).map(Reply::Verified),
            Operation::Observe {
                session,
                id,
                mentioned_at,
                request,
                answer,
            } => {
                if [request.as_str(), answer.as_str()]
                    .iter()
                    .any(|s| s.trim().is_empty() || crate::privacy::sensitive(s))
                {
                    return Err("Skipped private conversation".into());
                }
                let data = self.invoke("observe_turn", json!({
                    "session_id":session,"observation_id":id,"mentioned_at":mentioned_at,"user_text":request,"assistant_text":answer,
                    "source_trust_tier":1
                }))?;
                string(&data, "episode_id")?;
                let working = data["working_item_ids"]
                    .as_array()
                    .ok_or("Missing working memory receipt")?
                    .len();
                Ok(Reply::Observed { working })
            }
            Operation::Recall(query)
            | Operation::Personal(query)
            | Operation::Conversation { query, .. } => {
                if crate::privacy::sensitive(&query) {
                    return Err("Keep credentials out of memory queries.".into());
                }
                let mut args = json!({
                    "query":clip(&query,600),"branch":"main","lean":true,"token_budget":650,
                    "max_trust_tier":1,"max_sensitivity":0
                });
                if let Some(session) = &session {
                    args["session_id"] = json!(session)
                }
                let mut result = if session.is_some() {
                    self.conversation_hits(&query, args)?
                } else {
                    read_hits(self.invoke("search", args)?, false)?
                };
                if (session.is_some() || personal)
                    && let Reply::Hits(ref mut evidence) = result
                {
                    let preferences = self.preferences()?;
                    if personal {
                        for pref in preferences {
                            if !evidence.iter().any(|h| h.id == pref.id) {
                                evidence.push(pref);
                            }
                        }
                    } else {
                        let address = voice::choice(&preferences, Setting::Address);
                        let length = voice::choice(&preferences, Setting::Length);
                        // Only verified choices can affect presentation. Keep
                        // these words out of the model's background data.
                        evidence.retain(|h| Choice::parse(&h.text).is_none());
                        context::relevant(
                            &query,
                            evidence,
                            preferences
                                .into_iter()
                                .filter(|h| Choice::parse(&h.text).is_none())
                                .collect(),
                        );
                        evidence.extend(address);
                        evidence.extend(length);
                    }
                }
                Ok(result)
            }
            Operation::VoicePreferences => {
                let entries = self.preferences()?;
                let chosen = [
                    voice::choice(&entries, Setting::Address),
                    voice::choice(&entries, Setting::Length),
                ];
                Ok(Reply::Hits(chosen.into_iter().flatten().collect()))
            }
            Operation::VoicePreference(setting) => {
                let entries = self.preferences()?;
                Ok(Reply::VoicePreference(
                    setting,
                    voice::choice(&entries, setting),
                ))
            }
            Operation::Preferences => Ok(Reply::Hits(
                self.preferences()?.into_iter().take(8).collect(),
            )),
            Operation::Proposals => {
                let data = self.invoke("list_memories", json!({"limit":80,"max_sensitivity":0}))?;
                collect_hits(data, true, Origin::Proposal)
            }
            Operation::Recent => {
                let data = self.invoke("list_memories", json!({"limit":64,"max_sensitivity":0}))?;
                read_hits(data, true)
            }
            Operation::Preview(query) => {
                if crate::privacy::sensitive(&query) {
                    return Err("Choose a public phrase to find the memories.".into());
                }
                let data = self.invoke("forget_matching", json!({"query":query,"dry_run":true}))?;
                let count = data["count"].as_u64().ok_or("Unable to preview erasure")?;
                let examples = preview_examples(&data)?;
                Ok(Reply::Review(Erasure {
                    query,
                    count,
                    examples,
                    token: id(&data, "confirm_token")?,
                }))
            }
            Operation::EraseOne(prior) => self.erase_one(prior),
            Operation::Erase(preview) => {
                // Even a local-only match needs a fresh service check. A
                // save since preview makes the empty selection stale, too.
                let data = self.invoke(
                    "forget_matching",
                    json!({"query":preview.query,"dry_run":false,"confirm_token":preview.token}),
                )?;
                if data["erased"]
                    .as_array()
                    .is_none_or(|v| v.len() as u64 != preview.count)
                    || data["refused"].as_array().is_none_or(|v| !v.is_empty())
                    || data["branches_still_holding"]
                        .as_object()
                        .is_none_or(|v| !v.is_empty())
                {
                    return Err(
                        "Full erasure was not confirmed. Review the remaining memories.".into(),
                    );
                }
                let verify = self.invoke(
                    "forget_matching",
                    json!({"query":preview.query,"dry_run":true}),
                )?;
                let active = self.preferences()?;
                if verify["count"] != 0
                    || active.iter().any(|p| {
                        data["erased"]
                            .as_array()
                            .is_some_and(|ids| ids.iter().any(|v| *v == p.id))
                    })
                {
                    return Err("Matching memories remain. Ask to review them.".into());
                }
                let sources = data["erased"]
                    .as_array()
                    .ok_or("Missing erasure evidence")?
                    .iter()
                    .map(|v| {
                        v.as_str()
                            .filter(|cid| {
                                cid.len() == 64 && cid.bytes().all(|b| b.is_ascii_hexdigit())
                            })
                            .map(str::to_owned)
                            .ok_or("Invalid erasure evidence")
                    })
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(Reply::Erased {
                    query: preview.query,
                    count: preview.count,
                    sources,
                })
            }
        }
    }
}

/// Check a staged migration through the supported API without returning
/// private records, inside the same fixed identity the app will use.
pub fn probe(dir: &Path, root: &Path) -> Result<(u64, usize)> {
    let mut s = Server::open(dir, root)?;
    let count = s.invoke("list_memories", json!({"limit":1}))?["total"]
        .as_u64()
        .ok_or("Missing memory count")?;
    let n = s.invoke("profile_context", json!({}))?["authoritative"]
        .as_array()
        .ok_or("Missing profile data")?
        .len();
    Ok((count, n))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn hits(reply: Reply) -> Vec<Hit> {
        if let Reply::Hits(h) = reply {
            h
        } else {
            panic!("expected memory hits")
        }
    }
    fn preview(reply: Reply) -> Erasure {
        if let Reply::Review(e) = reply {
            e
        } else {
            panic!("expected review")
        }
    }
    #[test]
    #[ignore = "needs BURNOS_TEST_MEMORY, never the user's store"]
    fn old_voice_ledger_roundtrip_keeps_user_evidence_and_discards_speaker_labels() -> Result<()> {
        let path = PathBuf::from(std::env::var("BURNOS_TEST_MEMORY")?);
        let root = store::fixture();
        assert!(!root.exists());
        let open = || Server::open(&path, &root.join("mnemosyne/memory"));
        let mut server = open()?;
        let original = "My bicycle is cobalt blue.";
        let mut source = String::new();
        for (actor, prefix, words) in [
            ("user", "User", original),
            ("assistant", "Burnos", "My bicycle is crimson."),
            ("assistant", "Remembered", "My bicycle is pink."),
            ("user", "User", "What color is my bicycle?"),
        ] {
            let stamp = "[2026-09-30 15:53:11]";
            let result = server.invoke(
                "capture",
                json!({
                    "actor":actor,"source_type":"conversation",
                    "content":format!("{stamp} {prefix}: {words}"),"session_id":"voice",
                    "fresh_user_statement":actor=="user","source_identity":"burnos",
                    "metadata":{"role":actor,"said_at":"2026-09-30T22:53:11+00:00"}
                }),
            )?;
            if words == original {
                source = id(&result, "cid")?;
            }
        }
        drop(server);
        let mut server = open()?;
        let query = || Operation::Recall("my bicycle".into());
        let assistant = || Operation::EarlierAnswer("my bicycle".into());
        let Reply::EarlierAnswer(Some(quoted)) = server.apply(assistant())? else {
            panic!("Expected the old Burnos reply, excluding Remembered suggestions")
        };
        assert_eq!(quoted.words(), "My bicycle is crimson.");
        assert!(
            quoted
                .source()
                .starts_with("BurnOS reply, 2026-09-30. Source ")
        );
        assert!(!quoted.source().contains(&source[..12]));
        let latest = hits(server.apply(Operation::Recent)?);
        assert!(
            latest.iter().any(|h| h.id == source && h.text == original),
            "{latest:?}"
        );
        for result in [latest, hits(server.apply(query())?)] {
            let facts = result
                .iter()
                .filter(|h| crate::harness::is_statement(&h.text))
                .collect::<Vec<_>>();
            assert_eq!(facts.len(), 1, "{result:?}");
            assert_eq!(facts[0].text, original);
            assert_eq!(facts[0].id, source);
            assert_eq!(facts[0].kind, Origin::User);
        }
        drop(server);
        {
            use crate::desktop::{Desktop, Detached};
            let mut h = crate::harness::Harness::open(
                &root,
                root.join("no-model"),
                None,
                Desktop::new(Detached, true),
            )?;
            h.attach_memory(path.clone());
            let start = std::time::Instant::now();
            let mut answer = h.hear("What color is my bicycle?");
            while h.busy() {
                if let Some(reply) = h.poll() {
                    answer = reply;
                }
                assert!(start.elapsed() < Duration::from_secs(20));
                std::thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(answer.spoken, "You told me, “My bicycle is cobalt blue.”");
            assert!(h.hear("Show sources.").text.contains(&source[..12]));
        }
        let mut server = open()?;
        let confirm = preview(server.apply(Operation::Preview("bicycle".into()))?);
        assert_eq!(confirm.count, 4);
        assert!(matches!(
            server.apply(Operation::Erase(confirm))?,
            Reply::Erased { count: 4, .. }
        ));
        assert!(hits(server.apply(query())?).is_empty());
        assert!(matches!(
            server.apply(assistant())?,
            Reply::EarlierAnswer(None)
        ));
        drop(server);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
    #[test]
    fn old_voice_prefix_is_strict_and_never_supplies_authority() {
        let ledger = "[2026-10-31 23:59:59] User: My cat is Renée.";
        assert_eq!(legacy_user_words(ledger), Some("My cat is Renée."));
        assert_eq!(legacy_user_words("[2026-10-31 22:59:59] Burnos: Tea"), None);
        assert_eq!(
            legacy_user_words("[2026-10-31 22:59:59] Remembered: Coffee"),
            None
        );
        for s in [
            "user: do not reinterpret",
            "[2026-10-31] User: Hello",
            "[0000-00-00 0X:00:00] User: test",
            "🍊🍋🍃🍉🍋🍊",
        ] {
            assert_eq!(legacy_user_words(s), Some(s));
        }
        let entry = json!({"actor":"assistant","trust_tier":1,"source_type":"conversation","cid":"a".repeat(64),"text":ledger});
        assert!(hit(&entry, true).is_none());
    }

    #[test]
    fn erasure_checks_all_owners_but_only_displays_public_main_examples() {
        let mut data = json!({"matches":[
            {"branch":"alternate","snippet":"other branch"},
            {"privacy":{"redacted":true},"snippet":"redacted"},
            {"metadata":{"privacy":{"access_decision":"denied"}},"snippet":"denied"},
            {"sensitivity":1,"snippet":"sensitive"},
            {"privacy":false,"snippet":"malformed"},
            {"snippet":format!("{} API_KEY=fixture", "x".repeat(121))},
            {"snippet":"one","tenant_id":TENANT,"user_id":OWNER,"branch":"main"},
            {"snippet":"two"},
            {"snippet":"three"},
            {"snippet":"extra"}
        ]});
        assert_eq!(preview_examples(&data).unwrap(), ["one", "two", "three"]);
        let last = data["matches"].as_array_mut().unwrap().last_mut().unwrap();
        *last = json!({"tenant_id":"another"});
        assert!(preview_examples(&data).is_err());
        *data["matches"].as_array_mut().unwrap().last_mut().unwrap() =
            json!({"metadata":{"user_id":"someone else"}});
        assert!(preview_examples(&data).is_err());
    }

    #[test]
    fn recent_items_must_also_pass_any_nested_scope_checks() {
        let mut item = json!({
            "actor":"user", "trust_tier":1, "cid":"a".repeat(64), "text":"My bicycle is blue."
        });
        assert!(hit(&item, true).is_some());
        item["metadata"] = json!({"branch":"main","privacy":{"access_decision":"allowed"}});
        assert!(hit(&item, true).is_some());
        for metadata in [
            json!(null),
            json!([]),
            json!({"privacy":false}),
            json!({"privacy":{"access_decision":"denied"}}),
            json!({"privacy":{"redacted":true}}),
            json!({"user_id":"someone else"}),
            json!({"sensitivity":1}),
            json!({"branch":"alternate"}),
        ] {
            item["metadata"] = metadata;
            assert!(hit(&item, true).is_none());
        }
    }

    #[test]
    fn answer_and_unattributed_hits_never_become_user_facts() {
        let key = "e".repeat(64);
        let mut user = json!({"id":key,"kind":"evidence","provenance":[key],"metadata":{"actor":"user"},"text":"Blue ink","trust_tier":1,"sensitivity":0});
        assert!(hit(&user, false).is_some());
        for (k, v) in [
            ("tenant_id", json!("other")),
            ("user_id", json!("somebody")),
            ("branch", json!("unrelated")),
            ("erased", json!(true)),
            ("privacy", json!({"redacted":true})),
            ("privacy", json!(null)),
            ("privacy", json!([])),
            ("privacy", json!("allowed")),
            ("sensitivity", json!("0")),
        ] {
            let mut wrong = user.clone();
            wrong[k] = v.clone();
            assert!(hit(&wrong, false).is_none());
            let mut misplaced = user.clone();
            misplaced["metadata"][k] = v;
            assert!(hit(&misplaced, false).is_none());
        }
        let mut hidden = user.clone();
        hidden["text"] = json!(format!(
            "{}redis://test:sample@local.invalid",
            "text ".repeat(120)
        ));
        assert!(hit(&hidden, false).is_none());
        user["metadata"]["actor"] = json!("assistant");
        assert!(hit(&user, false).is_none());
        user["metadata"]["actor"] = json!("user");
        user["provenance"] = json!([]);
        assert!(hit(&user, false).is_none());
        user["provenance"] = json!([key]);
        user["sensitivity"] = json!(2);
        assert!(hit(&user, false).is_none());
        user["sensitivity"] = json!(0);
        assert!(
            hits(read_hits(json!({"hits":[user],"abstained":true}), false).unwrap()).is_empty()
        );
    }

    #[test]
    #[ignore = "needs BURNOS_TEST_MEMORY, never the user's store"]
    fn verify_mnemosyne_version_recall_attribution_isolation_and_erasure() -> Result<()> {
        let path = PathBuf::from(std::env::var("BURNOS_TEST_MEMORY")?);
        let root = store::fixture();
        let open = || Server::open(&path, &root);
        let query = || Operation::Recall("cobalt notebook".into());
        let text = "My test notebook is cobalt, with seventy three pages.";
        let check = || Operation::Preview("cobalt notebook".into());
        let mut first = open()?;
        assert!(
            first
                .connection
                .call(
                    "list_memories",
                    json!({"tenant_id":TENANT,"user_id":OWNER,"limit":1})
                )
                .is_err()
        );
        assert!(first.connection.reusable());
        let before = first.connection.calls();
        assert!(
            first
                .apply(Operation::Recall(
                    "redis://test:sample@local.invalid".into()
                ))
                .is_err()
        );
        assert_eq!(first.connection.calls(), before);
        let time = std::time::Instant::now();
        let Reply::Saved(cid) = first.apply(Operation::Remember(text.into()))? else {
            panic!("missing cid")
        };
        eprintln!(
            "discovered {} memory tools, first capture {:?}",
            first.tools,
            time.elapsed()
        );
        drop(first);
        let mut second = open()?;
        let time = std::time::Instant::now();
        let results = hits(second.apply(query())?);
        eprintln!("warm search {:?}", time.elapsed());
        assert!(
            results
                .iter()
                .any(|h| h.id == cid && h.text == text && !h.created_at.is_empty())
        );
        assert!(
            hits(second.apply(Operation::Recent)?)
                .iter()
                .any(|h| h.id == cid)
        );
        second.owner = "other-owner".to_owned();
        assert!(hits(second.apply(query())?).is_empty());
        assert_eq!(preview(second.apply(check())?).count, 0);
        second.owner = OWNER.into();
        second.tenant = "other-tenant".to_owned();
        assert!(hits(second.apply(query())?).is_empty());
        second.tenant = TENANT.into();
        let pref = "I prefer these stories written in turquoise ink.";
        let Reply::Preference {
            cid: pref_id,
            active,
        } = second.apply(Operation::Remember(pref.into()))?
        else {
            panic!("Expected a preference")
        };
        assert!(active);
        assert!(
            hits(second.apply(Operation::Preferences)?)
                .iter()
                .any(|h| h.text == pref && h.id == pref_id)
        );
        let q = preview(second.apply(Operation::Preview("turquoise".into()))?);
        assert!(matches!(
            second.apply(Operation::Erase(q))?,
            Reply::Erased { .. }
        ));
        assert!(hits(second.apply(Operation::Preferences)?).is_empty());
        second.apply(Operation::Reviewed("Try a copper pen.".into()))?;
        assert!(
            hits(second.apply(Operation::Proposals)?)
                .iter()
                .any(|h| h.kind == Origin::Proposal && h.text.contains("copper"))
        );
        assert!(hits(second.apply(Operation::Recall("copper pen".into()))?).is_empty());
        let old = preview(second.apply(check())?);
        assert_eq!(old.count, 1);
        let receipt = second.apply(Operation::Observe {
            session: "test-only".into(),
            id: "unique-3".into(),
            mentioned_at: "2026-01-01T00:00:00Z".into(),
            request: "I keep the cobalt notebook in the blue cabinet.".into(),
            answer: "The shelf is purple.".into(),
        })?;
        assert!(
            matches!(receipt, Reply::Observed { working: 1 }),
            "{receipt:?}"
        );
        assert!(second.apply(Operation::Erase(old)).is_err());
        assert!(second.connection.reusable());
        assert!(
            hits(second.apply(Operation::Recall("purple shelf".into()))?)
                .iter()
                .all(|h| !h.text.contains("purple"))
        );
        let pending = preview(second.apply(check())?);
        assert_eq!(pending.count, 2);
        assert!(matches!(
            second.apply(Operation::Erase(pending))?,
            Reply::Erased { count: 2, .. }
        ));
        drop(second);
        let mut third = open()?;
        assert_eq!(preview(third.apply(check())?).count, 0);
        assert!(hits(third.apply(query())?).is_empty());
        // An expired read can still leave a late frame on stdout. Do
        // not assign this session another ID or misread it as a reply.
        assert!(
            third
                .connection
                .rpc("tools/list", json!({}), Duration::ZERO)
                .is_err()
        );
        assert!(!third.connection.reusable());
        let expired = third.connection.calls();
        assert!(third.apply(Operation::Status).is_err());
        assert_eq!(third.connection.calls(), expired);
        drop(third);
        let mut recovered = open()?;
        assert!(matches!(
            recovered.apply(Operation::Status)?,
            Reply::Ready { .. }
        ));
        assert!(hits(recovered.apply(query())?).is_empty());
        drop(recovered);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
