//! A connection loads a catalog. Only a separate, explicit role approval
//! can route a real turn. Keys and grants live only for this app session.
use super::*;
use crate::cloud::{Connection, Provider, Route, Secret};

#[derive(Debug, Clone)]
pub(super) struct Choice {
    provider: Provider,
    model: String,
    role: Role,
}

struct Catalog {
    connection: Connection,
    models: Vec<String>,
}
struct Check {
    result: Receiver<Result<Catalog>>,
    cancel: Cancel,
}

const UNDO_WINDOW: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UndoScope {
    Chat,
    Agents,
    Both,
}

struct ProviderUndo {
    chat: Option<Route>,
    agents: Option<Route>,
    changed_role: UndoScope,
    at: Instant,
}

#[derive(Default)]
pub(super) struct Providers {
    prompt: Option<Provider>,
    check: Option<Check>,
    catalogs: Vec<Catalog>,
    selected: Option<Provider>,
    choices: Vec<String>,
    offset: usize,
    shown: Option<Instant>,
    pub(super) chat: Option<Route>,
    agents: Option<Route>,
    generation: u64,
    // Previous routes for the most recent role change, scoped by changed role
    // and timestamp. Disconnecting a provider purges matching routes.
    undo_routes: Option<ProviderUndo>,
}

pub(super) fn local_read(task: &str) -> bool {
    decision::literal_read(task, task).is_some()
}

const SIZE: usize = 4;
fn provider(s: &str) -> Option<Provider> {
    match s {
        "openai" | "open ai" | "open a i" => Some(Provider::OpenAI),
        "openrouter" | "open router" => Some(Provider::OpenRouter),
        _ => None,
    }
}

fn spoken_model(s: &str) -> String {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(|w| {
            number(w)
                .map(|n| n.to_string())
                .unwrap_or_else(|| w.to_lowercase())
        })
        .collect::<String>()
}
fn names(p: &Providers) -> String {
    let list = p
        .catalogs
        .iter()
        .map(|c| c.connection.provider.name())
        .collect::<Vec<_>>();
    if list.is_empty() {
        "None".into()
    } else {
        list.join(", ")
    }
}

impl Providers {
    pub(super) fn busy(&self) -> bool {
        self.check.is_some()
    }
    pub(super) fn connecting(&self) -> bool {
        self.busy() || self.prompt.is_some()
    }
    pub(super) fn contains_key(&self, text: &str) -> bool {
        self.catalogs
            .iter()
            .any(|c| c.connection.contains_key(text))
            || self
                .chat
                .as_ref()
                .is_some_and(|r| r.connection.contains_key(text))
            || self
                .agents
                .as_ref()
                .is_some_and(|r| r.connection.contains_key(text))
            || self.undo_routes.as_ref().is_some_and(|u| {
                u.chat
                    .as_ref()
                    .is_some_and(|r| r.connection.contains_key(text))
                    || u.agents
                        .as_ref()
                        .is_some_and(|r| r.connection.contains_key(text))
            })
    }
    pub(super) fn cancel_prompt(&mut self) {
        self.prompt = None;
        if let Some(check) = self.check.take() {
            check.cancel.store(true, Ordering::Release);
        }
    }
    pub(super) fn route(&self, role: &Role) -> Option<&Route> {
        match role {
            Role::Agent => self.agents.as_ref(),
            Role::Talk => self.chat.as_ref(),
            _ => None,
        }
    }
    pub(super) fn active(&self) -> bool {
        self.chat.is_some() || self.agents.is_some()
    }
    fn catalog(&self, provider: Provider) -> Option<&Catalog> {
        self.catalogs
            .iter()
            .find(|c| c.connection.provider == provider)
    }
    fn connect(&mut self, connection: Connection) -> Result<Reply> {
        let provider = connection.provider;
        if self.catalog(provider).is_some() {
            return self.list(provider, "");
        }
        let (tx, result) = mpsc::channel();
        self.cancel_prompt();
        let cancel = Cancel::default();
        let check = cancel.clone();
        std::thread::Builder::new()
            .name("burnos-check-provider".into())
            .spawn(move || {
                let data = connection
                    .catalog(&check)
                    .map(|models| Catalog { connection, models });
                let _ = tx.send(data);
            })?;
        self.check = Some(Check { result, cancel });
        Ok(Reply::new(
            Card::Credential,
            format!(
                "Checking {}. Your current models stay active.",
                provider.name()
            ),
        ))
    }
    fn list(&mut self, p: Provider, query: &str) -> Result<Reply> {
        let catalog = self.catalog(p).ok_or("Connect that provider first.")?;
        let query = spoken_model(query);
        self.choices = catalog
            .models
            .iter()
            .filter(|m| spoken_model(m).contains(&query))
            .cloned()
            .collect();
        self.offset = 0;
        self.selected = Some(p);
        self.page(0)
    }
    fn page(&mut self, direction: i8) -> Result<Reply> {
        let name = self
            .selected
            .ok_or("Connect OpenAI or OpenRouter first.")?
            .name();
        let count = self.choices.len();
        if count == 0 {
            self.shown = None;
            return Ok(Reply::new(
                Card::Cloud,
                "No matches. Say show cloud models or search cloud models for a name.",
            ));
        }
        if direction > 0 && self.offset + SIZE < count {
            self.offset += SIZE
        }
        if direction < 0 {
            self.offset = self.offset.saturating_sub(SIZE)
        }
        let end = (self.offset + SIZE).min(count);
        let labels = ["One", "Two", "Three", "Four"];
        let rows = self.choices[self.offset..end]
            .iter()
            .enumerate()
            .map(|(i, m)| format!("{}. {m}", self.offset + i + 1))
            .collect::<Vec<_>>();
        let hint = if end < count {
            "Say “Next cloud models” or “Use cloud chat model” with a number."
        } else {
            "Say “Use cloud chat model” or “Use cloud agent model” with a number."
        };
        let mut r = Reply::new(
            Card::Cloud,
            format!("{name} · {count} choices\n{}\n{hint}", rows.join("\n")),
        );
        let mut fields = vec![(
            "Provider",
            if self.offset == 0 {
                format!("{name} · {count} choices")
            } else {
                format!("{name} · {}–{end} of {count}", self.offset + 1)
            },
        )];
        if self.offset == 0 {
            fields.extend(
                self.choices[self.offset..end]
                    .iter()
                    .enumerate()
                    .map(|(i, m)| (labels[i], m.clone())),
            );
        } else {
            fields.extend(rows.into_iter().map(|row| ("Model", row)));
        }
        r.view = View::Facts { rows: fields, hint };
        self.shown = Some(Instant::now());
        Ok(r)
    }
    fn select(&self, role: Role, which: &str) -> Result<Choice> {
        let p = self.selected.ok_or("Connect a provider first.")?;
        if self
            .shown
            .is_none_or(|t| t.elapsed() > Duration::from_secs(180))
        {
            return Err("Say show cloud models and choose again.".into());
        }
        let n = number(match which.trim_start_matches("number ") {
            "too" => "two",
            s => s,
        })
        .and_then(|n| n.checked_sub(1))
        .ok_or("Say the cloud model number.")? as usize;
        let model = self
            .choices
            .get(n)
            .filter(|_| (self.offset..self.offset + SIZE).contains(&n))
            .ok_or("Use a number on the current page of cloud models.")?
            .clone();
        Ok(Choice {
            model,
            provider: p,
            role,
        })
    }
}

impl Harness {
    pub(crate) fn hosted_roles(&self) -> Option<&'static str> {
        match (
            self.providers.chat.is_some(),
            self.providers.agents.is_some(),
        ) {
            (true, true) => Some("Cloud · both"),
            (true, false) => Some("Cloud chat"),
            (false, true) => Some("Cloud agents"),
            _ => None,
        }
    }
    pub(crate) fn take_provider_prompt(&mut self) -> Option<Provider> {
        self.providers.prompt.take()
    }

    pub(crate) fn connect_provider(&mut self, p: Provider, key: Secret) -> Reply {
        self.providers
            .connect(Connection::new(p, key))
            .unwrap_or_else(Reply::error)
    }

    pub(super) fn poll_provider(&mut self) -> Option<Reply> {
        let check = self.providers.check.as_ref()?;
        let data = match check.result.try_recv() {
            Ok(r) => r,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(_) => Err("The provider connection stopped.".into()),
        };
        self.providers.check = None;
        if self.muted || self.input_off || self.dictating || !self.awake || self.has_pending() {
            return None;
        }
        Some(match data {
            Err(e) => Reply::error(e),
            Ok(catalog) => {
                let p = catalog.connection.provider;
                self.providers.catalogs.push(catalog);
                self.providers.list(p, "").unwrap_or_else(Reply::error)
            }
        })
    }
    pub(super) fn provider_status(&self) -> Reply {
        let show = |role: &Role, local: &crate::models::Selection| {
            self.providers
                .route(role)
                .map(Route::label)
                .unwrap_or_else(|| format!("Local · {}", local.label()))
        };
        let chat = show(&Role::Talk, &self.profile().chat_model);
        let agents = show(&Role::Agent, &self.profile().agent_model);
        let names = names(&self.providers);
        let hint = if self.providers.catalogs.is_empty() {
            "Voice stays on this device. Say “Show providers” for optional cloud models."
        } else {
            "Connections last until quit. Say “Use local” to disconnect."
        };
        let mut r = Reply::new(
            Card::Cloud,
            format!("Connected · {names}\nChat · {chat}\nAgents · {agents}\n{hint}"),
        );
        r.view = View::Facts {
            rows: vec![("Connected", names), ("Chat", chat), ("Agents", agents)],
            hint,
        };
        r
    }

    fn route_name(route: &Option<Route>) -> String {
        route
            .as_ref()
            .map(|r| r.label())
            .unwrap_or_else(|| "local".into())
    }

    fn same_route(a: &Option<Route>, b: &Option<Route>) -> bool {
        match (a, b) {
            (None, None) => true,
            (Some(a), Some(b)) => {
                a.connection.provider == b.connection.provider && a.model == b.model
            }
            _ => false,
        }
    }

    fn remember_provider_change(&mut self, before: (Option<Route>, Option<Route>)) {
        let chat_changed = !Self::same_route(&before.0, &self.providers.chat);
        let agents_changed = !Self::same_route(&before.1, &self.providers.agents);
        let changed_role = match (chat_changed, agents_changed) {
            (true, true) => UndoScope::Both,
            (true, false) => UndoScope::Chat,
            (false, true) => UndoScope::Agents,
            (false, false) => return,
        };
        self.providers.undo_routes = Some(ProviderUndo {
            chat: if chat_changed { before.0 } else { None },
            agents: if agents_changed { before.1 } else { None },
            changed_role,
            at: Instant::now(),
        });
    }

    fn purge_undo(&mut self, provider: Option<Provider>) {
        let Some(p) = provider else {
            self.providers.undo_routes = None;
            return;
        };
        let Some(mut undo) = self.providers.undo_routes.take() else {
            return;
        };
        let matches_p = |r: &Option<Route>| r.as_ref().is_some_and(|r| r.connection.provider == p);
        let connected = |r: &Option<Route>| {
            r.as_ref()
                .is_none_or(|r| self.providers.catalog(r.connection.provider).is_some())
        };
        let keep_chat = matches!(undo.changed_role, UndoScope::Chat | UndoScope::Both)
            && !matches_p(&undo.chat)
            && connected(&undo.chat)
            && !Self::same_route(&undo.chat, &self.providers.chat);
        let keep_agents = matches!(undo.changed_role, UndoScope::Agents | UndoScope::Both)
            && !matches_p(&undo.agents)
            && connected(&undo.agents)
            && !Self::same_route(&undo.agents, &self.providers.agents);
        if !keep_chat {
            undo.chat = None;
        }
        if !keep_agents {
            undo.agents = None;
        }
        undo.changed_role = match (keep_chat, keep_agents) {
            (true, true) => UndoScope::Both,
            (true, false) => UndoScope::Chat,
            (false, true) => UndoScope::Agents,
            (false, false) => return,
        };
        self.providers.undo_routes = Some(undo);
    }

    fn undo_provider_change(&mut self) -> Result<Reply> {
        let Some(undo) = self.providers.undo_routes.take() else {
            return Ok(Reply::new(
                Card::Cloud,
                "There is no provider change to undo.",
            ));
        };
        let restore_chat = matches!(undo.changed_role, UndoScope::Chat | UndoScope::Both);
        let restore_agents = matches!(undo.changed_role, UndoScope::Agents | UndoScope::Both);
        let valid = |r: &Option<Route>| {
            r.as_ref()
                .is_none_or(|r| self.providers.catalog(r.connection.provider).is_some())
        };
        if (restore_chat && !valid(&undo.chat)) || (restore_agents && !valid(&undo.agents)) {
            return Ok(Reply::new(
                Card::Cloud,
                "There is no provider change to undo.",
            ));
        }
        let mut next_grant = self.providers.generation;
        let mut regrant = |route: Option<Route>| -> Result<Option<Route>> {
            match route {
                Some(mut r) => {
                    next_grant = next_grant
                        .checked_add(1)
                        .ok_or("Restart BurnOS to start another cloud session.")?;
                    r.grant = next_grant;
                    Ok(Some(r))
                }
                None => Ok(None),
            }
        };
        let restored_chat = if restore_chat {
            regrant(undo.chat)?
        } else {
            None
        };
        let restored_agents = if restore_agents {
            regrant(undo.agents)?
        } else {
            None
        };
        let mut cancel_result = Ok(());
        if restore_chat {
            cancel_result = cancel_result.and(self.stop_chat());
        }
        if restore_agents {
            cancel_result = cancel_result.and(self.deactivate_roles_inner(false, true, false));
        }
        self.providers.generation = next_grant;
        if restore_chat {
            self.providers.chat = restored_chat;
            self.session.clear();
            self.memory.sources.clear();
            self.data().new_conversation()?;
            self.store.save()?;
        }
        if restore_agents {
            self.providers.agents = restored_agents;
        }
        cancel_result?;
        let text = match undo.changed_role {
            UndoScope::Chat => format!("Back to {}.", Self::route_name(&self.providers.chat)),
            UndoScope::Agents => {
                format!(
                    "Back to {} for agents.",
                    Self::route_name(&self.providers.agents)
                )
            }
            UndoScope::Both => {
                let chat_name = Self::route_name(&self.providers.chat);
                let agents_name = Self::route_name(&self.providers.agents);
                if chat_name == agents_name {
                    format!("Back to {chat_name}.")
                } else {
                    format!("Back to {chat_name} for chat and {agents_name} for agents.")
                }
            }
        };
        Ok(Reply::new(Card::Cloud, text))
    }

    pub(super) fn deactivate_roles(&mut self, chat: bool, agents: bool) -> Result<()> {
        self.deactivate_roles_inner(chat, agents, true)
    }

    fn deactivate_roles_inner(
        &mut self,
        chat: bool,
        agents: bool,
        record_undo: bool,
    ) -> Result<()> {
        let before = (self.providers.chat.clone(), self.providers.agents.clone());
        let reset = chat && self.providers.chat.take().is_some();
        if agents {
            self.providers.agents = None
        }
        let running = self
            .profile()
            .jobs
            .iter()
            .filter(|j| {
                j.status == Status::Running
                    && j.provider.is_some()
                    && (chat && j.role == Role::Talk || agents && j.role == Role::Agent)
            })
            .map(|j| j.id)
            .collect::<Vec<_>>();
        // Revoke authority and signal every worker even if saving one of
        // the cancellations fails (e.g. a full disk).
        let mut result = Ok(());
        for id in running {
            result = result.and(self.cancel(id, false));
        }
        if record_undo {
            self.remember_provider_change(before);
        }
        if reset {
            self.session.clear();
            self.memory.sources.clear();
            self.data().new_conversation()?;
            self.store.save()?;
        }
        result
    }
    fn disconnect_provider(&mut self, provider: Option<Provider>) -> Result<Reply> {
        self.providers.cancel_prompt();
        let affected = |r: &Route| provider.is_none_or(|p| p == r.connection.provider);
        let chat = self.providers.chat.as_ref().is_some_and(affected);
        let agents = self.providers.agents.as_ref().is_some_and(affected);
        self.providers
            .catalogs
            .retain(|c| provider.is_some_and(|p| p != c.connection.provider));
        if provider.is_none() || provider == self.providers.selected {
            self.providers.shown = None;
            self.providers.choices.clear();
            self.providers.selected = self
                .providers
                .catalogs
                .first()
                .map(|c| c.connection.provider);
        }
        let result = self.deactivate_roles_inner(chat, agents, false);
        self.purge_undo(provider);
        result?;
        if self.providers.catalogs.is_empty() {
            Ok(Reply::new(
                Card::Privacy,
                "Cloud models disconnected. Chat, agents and voice run on this device.",
            ))
        } else {
            Ok(self.provider_status())
        }
    }
    pub(super) fn activate_route(&mut self, choice: Choice) -> Result<Reply> {
        let before = (self.providers.chat.clone(), self.providers.agents.clone());
        let c = self
            .providers
            .catalog(choice.provider)
            .filter(|c| c.models.contains(&choice.model))
            .ok_or("The provider or model changed. Choose again.")?;
        let grant = self
            .providers
            .generation
            .checked_add(1)
            .ok_or("Restart BurnOS to start another cloud session.")?;
        let route = Route {
            grant,
            model: choice.model,
            connection: c.connection.clone(),
        };
        self.providers.generation = grant;
        let name = route.label();
        let (role, scope) = match choice.role {
            Role::Talk => {
                self.stop_chat()?;
                self.session.clear();
                self.data().new_conversation()?;
                self.store.save()?;
                self.memory.sources.clear();
                self.providers.chat = Some(route);
                ("new chats", "I started a fresh conversation.")
            }
            Role::Agent => {
                self.deactivate_roles_inner(false, true, false)?;
                self.providers.agents = Some(route);
                (
                    "new agent requests",
                    "Workspace tools and saved skills stay local.",
                )
            }
            _ => return Err("Only chats or agents can use a cloud model.".into()),
        };
        self.remember_provider_change(before.clone());
        let old = if choice.role == Role::Talk {
            Self::route_name(&before.0)
        } else {
            Self::route_name(&before.1)
        };
        Ok(Reply::new(
            Card::Cloud,
            format!(
                "Provider changed from {old} to {name}. {name} is on for {role}. {scope} Say undo to go back."
            ),
        ))
    }

    fn connections(&self) -> Reply {
        let mut r = Reply::new(
            Card::Credential,
            "Say connect OpenAI or connect OpenRouter. Enter a provider API key only in the private field. Local chat works without an account.",
        );
        r.view = View::Facts {
            rows: vec![
                ("Available", "OpenAI · OpenRouter".into()),
                ("Connected", names(&self.providers)),
                ("Key storage", "This session".into()),
            ],
            hint: "Say “Connect OpenAI” or “Connect OpenRouter”. Never say a key aloud.",
        };
        r
    }

    pub(super) fn provider_command(&mut self, line: &str) -> Result<Option<Reply>> {
        let line = commands::polite(line);
        if let Some(p) =
            suffix(line, &["disconnect ", "remove ", "sign out of "]).and_then(provider)
        {
            return self.disconnect_provider(Some(p)).map(Some);
        }
        if let Some(p) = suffix(line, &["connect ", "set up ", "add "]).and_then(provider) {
            if self.providers.catalog(p).is_some() {
                return self.providers.list(p, "").map(Some);
            }
            self.providers.prompt = Some(p);
            return Ok(Some(Reply::silent(
                Card::Credential,
                format!(
                    "{} · Enter the API key in the private field. Keep it out of voice and chat.",
                    p.name()
                ),
            )));
        }
        if let Some(p) = suffix(line, &["show ", "list "])
            .and_then(|x| x.strip_suffix(" models"))
            .and_then(provider)
        {
            return self.providers.list(p, "").map(Some);
        }
        if matches!(line, "undo provider change" | "undo the provider change") {
            return self.undo_provider_change().map(Some);
        }
        if matches!(line, "undo" | "undo that")
            && self
                .providers
                .undo_routes
                .as_ref()
                .is_some_and(|u| u.at.elapsed() <= UNDO_WINDOW)
        {
            return self.undo_provider_change().map(Some);
        }
        match line {
            "sign in" | "show providers" | "show connections" | "connect an account"
            | "add an api key" | "show api key" | "connect" => return Ok(Some(self.connections())),
            "sign in with chatgpt"
            | "connect chatgpt"
            | "sign in with chat gpt"
            | "connect chat gpt" => {
                return Ok(Some(Reply::new(
                    Card::Credential,
                    "ChatGPT sign-in is separate from API access. Use local chat, or say connect OpenAI if you have an API key.",
                )));
            }
            "use local mode"
            | "stay offline"
            | "use this offline"
            | "use local"
            | "go offline"
            | "disconnect cloud"
            | "disconnect providers"
            | "disconnect all providers"
            | "disconnect"
            | "turn off cloud"
            | "disable cloud"
            | "switch to local"
            | "local only" => {
                return self.disconnect_provider(None).map(Some);
            }
            "use local chat" | "use local agents" => {
                self.deactivate_roles(line == "use local chat", line == "use local agents")?;
                return Ok(Some(self.provider_status()));
            }
            "privacy" | "cloud status" | "provider status" => {
                return Ok(Some(self.provider_status()));
            }
            "next cloud models" | "more cloud models" | "previous cloud models" => {
                return self
                    .providers
                    .page(if line.starts_with("previous") { -1 } else { 1 })
                    .map(Some);
            }
            _ => {}
        }
        let query = if matches!(
            line,
            "show cloud models" | "list cloud models" | "choose cloud model" | "cloud models"
        ) {
            Some("")
        } else {
            suffix(
                line,
                &[
                    "search cloud models for ",
                    "find cloud models for ",
                    "show cloud models for ",
                ],
            )
        };
        if let Some(query) = query {
            return match self.providers.selected {
                Some(p) => self.providers.list(p, query).map(Some),
                None => Ok(Some(self.connections())),
            };
        }
        for (prefix, role, scope) in [
            (
                "use cloud chat model ",
                Role::Talk,
                "Send new chat text and recent turns from this connection",
            ),
            (
                "use cloud model ",
                Role::Talk,
                "Send new chat text and recent turns from this connection",
            ),
            (
                "use cloud agent model ",
                Role::Agent,
                "Send new agent goals",
            ),
        ] {
            if let Some(n) = line.strip_prefix(prefix) {
                let choice = self.providers.select(role, n)?;
                let prompt = format!(
                    "{scope} to {} using {} until quit? Charges may apply. Memory and files stay local.",
                    choice.provider.name(),
                    choice.model
                );
                return Ok(Some(self.review(Action::UseCloud(choice), prompt)));
            }
        }
        if [
            "disconnect ",
            "use cloud ",
            "connect open",
            "use local model ",
            "cloud model ",
        ]
        .iter()
        .any(|s| line.starts_with(s))
        {
            return Ok(Some(Reply::new(
                Card::Cloud,
                "Say show cloud models, or use local to disconnect.",
            )));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud::tests::{FAKE, completion, fixture, read, reply};
    use crate::desktop::{Desktop, Detached};
    use crate::store;
    use serde_json::{Value, json};
    use std::{fs, net::TcpStream, thread};

    fn open(dir: &Path) -> Harness {
        Harness::open(
            dir,
            dir.join("no-model"),
            None,
            Desktop::new(Detached, true),
        )
        .unwrap()
    }

    fn wait(h: &mut Harness) -> Reply {
        let start = Instant::now();
        let mut last = None;
        while h.busy() {
            if let Some(r) = h.poll() {
                last = Some(r)
            }
            assert!(start.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(2));
        }
        last.expect("A catalog, answer or review")
    }

    fn approve(h: &mut Harness) -> Reply {
        for _ in 0..10 {
            let words = h.pending.as_ref().unwrap().words.clone();
            if !words.is_empty() {
                return h.hear(&words);
            }
            assert_eq!(h.hear("read more").card, Card::Approval)
        }
        panic!("Unbounded review")
    }

    fn catalog(socket: &mut TcpStream) {
        let (headers, body) = read(socket);
        assert!(headers.starts_with("GET /v1/models "));
        assert!(body.is_empty());
        reply(
            socket,
            r#"{"data":[{"id":"gpt-example"},{"id":"gpt-nano"},{"id":"gpt-a"},{"id":"gpt-b"},{"id":"gpt-c"},{"id":"gpt-d"}]}"#,
            "application/json",
        );
    }

    fn connect(h: &mut Harness, c: Connection) {
        assert_eq!(h.hear("Please connect Open AI").card, Card::Credential);
        assert_eq!(h.take_provider_prompt(), Some(Provider::OpenAI));
        assert_eq!(h.take_provider_prompt(), None);
        h.providers.connect(c).unwrap();
        let r = wait(h);
        assert_eq!(r.card, Card::Cloud, "{}", r.text);
        assert!(r.text.contains("gpt-nano"));
        assert!(!h.providers.active());
        assert_eq!(h.hosted_roles(), None);
    }

    fn post(socket: &mut TcpStream, input: Value, response: &str) {
        let (headers, body) = read(socket);
        assert!(headers.starts_with("POST /v1/responses "));
        let text = std::str::from_utf8(&body).unwrap();
        assert!(!text.contains(FAKE));
        assert!(!text.contains("LOCAL_ONLY"));
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["input"], input);
        assert_eq!(body["model"], "gpt-nano");
        assert_eq!(body["store"], false);
        let mut event = completion(response);
        if response == "Usually yellow." {
            event=event.replace("\"status\":\"completed\"",r#""status":"completed","usage":{"input_tokens":97,"output_tokens":6,"total_tokens":103,"input_tokens_details":{"cached_tokens":18}}"#);
        }
        reply(socket, &event, "text/event-stream");
    }

    #[test]
    fn only_the_same_approved_chat_returns_to_the_service() {
        let mut n = 0;
        let (c, t) = fixture(
            Provider::OpenAI,
            move |mut s| {
                n += 1;
                match n {
                    1 => catalog(&mut s),
                    2 => post(
                        &mut s,
                        json!([{"role":"user","content":"What color are bananas?"}]),
                        "Usually yellow.",
                    ),
                    3 => post(
                        &mut s,
                        json!([
                            {"role":"user","content":"What color are bananas?"},
                            {"role":"assistant","content":"Usually yellow."},
                            {"role":"user","content":"And when unripe?"}
                        ]),
                        r#"{"tool":"write","path":"no.txt","content":"no"}"#,
                    ),
                    _ => unreachable!(),
                }
            },
            3,
        );
        let dir = store::fixture();
        let mut h = open(&dir);
        h.data().remember_turn(Dialogue {
            request: "LOCAL_ONLY prompt".into(),
            answer: "LOCAL_ONLY answer".into(),
            ..Default::default()
        });
        h.data().facts.push(store::Fact {
            text: "LOCAL_ONLY fact".into(),
            created: now(),
            source: "owner".into(),
        });
        h.memory.sources.push("LOCAL_ONLY recall".into());
        connect(&mut h, c);
        assert_eq!(h.hear("Use cloud chat model five").card, Card::Error);
        assert!(h.hear("Next cloud models").text.contains("gpt-example"));
        assert_eq!(h.hear("Use cloud chat model one").card, Card::Error);
        assert!(
            h.hear("Search cloud models for GPT nano")
                .text
                .contains("gpt-nano")
        );
        assert_eq!(h.hear("Use cloud chat model one").card, Card::Approval);
        assert!(!h.providers.active());
        assert_eq!(h.hear("Yes").card, Card::Error);
        assert!(!h.providers.active());
        assert_eq!(h.hear("Use cloud chat model one").card, Card::Approval);
        assert_eq!(approve(&mut h).card, Card::Cloud);
        assert!(h.providers.chat.is_some() && h.providers.agents.is_none());
        assert_eq!(h.hosted_roles(), Some("Cloud chat"));
        assert!(h.profile().recent_chat().is_empty());
        for secret in [
            FAKE,
            "My key is a fictional phrase",
            "S K proj pretend only",
            "sk-example-only",
            "Open Router key fictional",
        ] {
            assert_eq!(h.hear(secret).card, Card::Credential);
        }
        assert!(h.profile().jobs.is_empty());
        h.hear("What color are bananas?");
        assert_eq!(wait(&mut h).text, "Usually yellow.");
        let context = h.hear("Show context window");
        assert!(
            context.text.contains("97 input and 6 output")
                && context.text.contains("18 input tokens were reused"),
            "{context:?}"
        );
        assert!(!context.text.contains("of 4096"));
        h.hear("And when unripe?");
        assert!(wait(&mut h).text.contains("no.txt"));
        assert!(h.hear("Show token usage").text.contains("didn't report"));
        assert!(!h.has_pending());
        assert!(!dir.join("workspace/no.txt").exists());
        assert_eq!(h.profile().recent_chat().len(), 2);
        t.join().unwrap();
        assert!(
            h.hear("Resume conversation one")
                .text
                .contains("local chat")
        );
        assert!(h.providers.chat.is_none());
        assert!(!h.hear("Show token usage").text.contains("97 input"));
        assert!(
            h.hear("What was my last question")
                .text
                .contains("LOCAL_ONLY prompt")
        );
        assert_eq!(h.hear("Disconnect OpenAI").card, Card::Privacy);
        assert!(h.providers.catalogs.is_empty());
        let bytes = fs::read_to_string(dir.join("profile.json")).unwrap();
        assert!(!bytes.contains(FAKE));
        assert!(!bytes.contains("hosted") && !bytes.contains("grant"));
        drop(h);
        let h = open(&dir);
        assert!(h.profile().history.iter().all(|d| d.hosted.is_none()));
        assert!(!h.providers.active() && h.providers.catalogs.is_empty());
        drop(h);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_model_cannot_introduce_phantom_file_choices() {
        let mut n = 0;
        let (c, t) = fixture(
            Provider::OpenAI,
            move |mut s| {
                n += 1;
                match n {
                    1 => catalog(&mut s),
                    2 => post(
                        &mut s,
                        json!([{"role":"user","content":"inspect the example"}]),
                        r#"{"tool":"clarify","question":"Which file?","choices":["notes.md","draft.md"]}"#,
                    ),
                    _ => unreachable!(),
                }
            },
            2,
        );
        let dir = store::fixture();
        let mut h = open(&dir);
        connect(&mut h, c);
        assert_eq!(h.hear("Use cloud agent model one").card, Card::Approval);
        approve(&mut h);
        h.hear("Start a subagent to inspect the example");
        let r = wait(&mut h);
        assert!(
            r.text.contains("inspect the example")
                && !r.text.contains(".md")
                && !r.spoken.contains(".md"),
            "{r:?}"
        );
        assert!(matches!(r.view,View::Question{choices,..} if choices.is_empty()));
        assert!(h.has_pending());
        assert_eq!(h.profile().jobs[0].status, Status::Review);
        h.hear("No, no, no, stop.");
        assert_eq!(h.profile().jobs[0].status, Status::Cancelled);
        assert!(!h.has_pending() && fs::read_dir(&h.workspace).unwrap().next().is_none());
        t.join().unwrap();
        drop(h);
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn hosted_agent_returns_for_local_review_and_keeps_local_results_private() {
        let mut n = 0;
        let (c, t) = fixture(
            Provider::OpenAI,
            move |mut s| {
                n += 1;
                match n {
                    1 => catalog(&mut s),
                    2 => post(
                        &mut s,
                        json!([{"role":"user","content":"prepare a note"}]),
                        r#"{"tool":"write","path":"note.txt","content":"Synthetic words"}"#,
                    ),
                    3 => post(
                        &mut s,
                        json!([{"role":"user","content":"inspect the example"}]),
                        r#"{"tool":"read","path":"example.txt"}"#,
                    ),
                    _ => unreachable!(),
                }
            },
            3,
        );
        let dir = store::fixture();
        let mut h = open(&dir);
        fs::write(dir.join("workspace/example.txt"), "LOCAL_ONLY contents").unwrap();
        h.data().remember_turn(Dialogue {
            request: "LOCAL_ONLY".into(),
            answer: "LOCAL_ONLY".into(),
            ..Default::default()
        });
        connect(&mut h, c);
        assert_eq!(h.hear("Use cloud agent model one").card, Card::Approval);
        assert_eq!(approve(&mut h).card, Card::Cloud);
        assert!(h.providers.chat.is_none() && h.providers.agents.is_some());
        assert_eq!(h.hosted_roles(), Some("Cloud agents"));
        h.hear("Start an agent to prepare a note");
        let r = wait(&mut h);
        assert_eq!(r.card, Card::Approval, "{}", r.text);
        assert!(r.text.contains("note.txt"));
        let note = dir.join("workspace/note.txt");
        assert!(!note.exists());
        approve(&mut h);
        assert_eq!(fs::read_to_string(note).unwrap(), "Synthetic words");
        h.hear("Start a subagent to inspect the example");
        assert!(wait(&mut h).text.contains("LOCAL_ONLY contents"));
        h.hear("Start a subagent to count files");
        assert!(wait(&mut h).text.contains("2 visible files"));
        assert!(h.profile().jobs.last().unwrap().provider.is_none());
        t.join().unwrap();
        assert_eq!(h.hear("Use local").card, Card::Privacy);
        assert_eq!(h.hear("Retry task one").card, Card::Error);
        let (c, t) = fixture(Provider::OpenAI, |mut s| catalog(&mut s), 1);
        connect(&mut h, c);
        t.join().unwrap();
        h.hear("Use cloud agent model one");
        approve(&mut h);
        assert!(h.hear("Retry task one").text.contains("approval ended"));
        assert!(!h.busy());
        drop(h);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[ignore = "requires BURNOS_TEST_MEMORY"]
    fn skill_lookups_never_follow_a_cloud_agent_grant() -> Result<()> {
        let (c, t) = fixture(Provider::OpenAI, |mut socket| catalog(&mut socket), 1);
        let dir = store::fixture();
        let mut h = open(&dir);
        h.attach_memory(std::env::var("BURNOS_TEST_MEMORY")?.into());
        connect(&mut h, c);
        t.join().unwrap();
        h.hear("Use cloud agent model one");
        approve(&mut h);
        assert!(h.providers.agents.is_some());
        h.hear("Teach a skill called inventory to count files");
        approve(&mut h);
        assert!(wait(&mut h).text.contains("Saved"));
        assert!(h.discover_skills("check inventory", false).is_none());
        assert!(h.discover_skills("count files", true).is_none());
        assert!(
            h.discover_skills("answer this question using inventory", true)
                .is_none()
        );
        h.hear("Start a local agent to check inventory");
        assert!(wait(&mut h).text.contains("inventory"));
        h.hear("Review skill one");
        assert!(wait(&mut h).text.contains("count files"));
        h.hear("Cancel");
        h.hear("Turn off skill suggestions");
        h.hear("Start an agent to run my inventory skill");
        assert!(wait(&mut h).text.contains("count files"));
        approve(&mut h);
        assert!(wait(&mut h).text.contains("visible file"));
        assert_eq!(h.profile().jobs.len(), 1);
        let job = &h.profile().jobs[0];
        assert!(job.provider.is_none() && job.grant.is_none() && job.skill.is_some());
        assert!(h.profile().history.is_empty());
        drop(h);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    #[ignore = "requires BURNOS_TEST_MEMORY"]
    fn explicit_memory_tasks_cannot_inherit_a_cloud_route_or_survive_pause() -> Result<()> {
        let (c, t) = fixture(Provider::OpenAI, |mut socket| catalog(&mut socket), 1);
        let dir = store::fixture();
        let mut h = open(&dir);
        h.attach_memory(std::env::var("BURNOS_TEST_MEMORY")?.into());
        h.model = brain::Dispatcher::dormant();
        connect(&mut h, c);
        t.join().unwrap();
        h.hear("Use cloud agent model one");
        approve(&mut h);
        assert!(h.providers.agents.is_some());
        h.hear("Remember that I prefer autumn postcards.");
        assert!(wait(&mut h).text.contains("Saved your preference"));
        h.hear("Show my preferences");
        assert!(wait(&mut h).text.contains("autumn postcards"));
        let r = h.hear("Use preference one to draft a greeting.");
        assert_eq!(r.card, Card::Approval);
        assert!(r.text.contains("local agent") && r.text.contains("autumn postcards"));
        assert!(h.profile().jobs.is_empty());
        approve(&mut h);
        let start = Instant::now();
        while h.memory.busy() {
            h.poll();
            assert!(start.elapsed() < Duration::from_secs(4));
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(h.profile().jobs.len(), 1);
        let job = &h.profile().jobs[0];
        assert!(job.provider.is_none() && job.grant.is_none() && job.memory_source.is_some());
        assert_eq!(job.status, Status::Running);
        let late = Event::Propose {
            id: job.id,
            run: job.run,
            tool: brain::Tool::Write {
                path: "late.txt".into(),
                content: "cancelled".into(),
            },
            trace: vec![],
        };
        assert!(h.hear("Pause memory").text.contains("paused"));
        assert!(h.apply_event(late)?.is_none());
        assert!(!h.has_pending());
        assert!(h.providers.agents.is_some());
        assert_eq!(h.profile().jobs[0].status, Status::Cancelled);
        assert_eq!(h.hear("Retry task one").card, Card::Error);
        assert!(!h.busy());
        drop(h);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn active_cloud_agents_cannot_inherit_results_or_override_an_explicit_local_pair() -> Result<()>
    {
        let (c, t) = fixture(Provider::OpenAI, |mut socket| catalog(&mut socket), 1);
        let dir = store::fixture();
        let mut h = open(&dir);
        h.model = brain::Dispatcher::dormant();
        connect(&mut h, c);
        t.join().unwrap();
        h.hear("Use cloud agent model one");
        approve(&mut h);
        assert!(h.providers.agents.is_some());
        h.hear("Start two local agents, one to describe the sky and one to list files.");
        assert_eq!(h.profile().jobs.len(), 2);
        let start = Instant::now();
        while h.profile().jobs[1].status == Status::Running {
            h.poll();
            assert!(start.elapsed() < Duration::from_secs(3));
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(h.hear("Explain task two.").card, Card::Task);
        assert_eq!(h.profile().jobs[2].result_inputs, [(2, 1)]);
        assert!(
            h.profile()
                .jobs
                .iter()
                .all(|j| j.provider.is_none() && j.grant.is_none())
        );
        h.hard_stop();
        drop(h);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn offline_stops_inflight_requests_and_ignores_late_responses() {
        let (tx, rx) = mpsc::channel();
        let (finish, release) = mpsc::channel();
        let mut first = true;
        let (c, t) = fixture(
            Provider::OpenAI,
            move |mut s| {
                if first {
                    first = false;
                    catalog(&mut s)
                } else {
                    let _ = read(&mut s);
                    tx.send(()).unwrap();
                    let _ = release.recv_timeout(Duration::from_secs(4));
                }
            },
            2,
        );
        let dir = store::fixture();
        let mut h = open(&dir);
        h.hear("connect openrouter");
        h.hear("show settings");
        assert_eq!(h.take_provider_prompt(), None);
        connect(&mut h, c);
        h.hear("Use cloud chat model one");
        approve(&mut h);
        h.hear("What is tomorrow?");
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let now = Instant::now();
        assert_eq!(h.hear("Go offline").card, Card::Privacy);
        assert!(now.elapsed() < Duration::from_millis(500));
        assert!(!h.busy() && !h.providers.active());
        let j = &h.profile().jobs[0];
        assert_eq!(j.status, Status::Cancelled);
        let late = Event::Done {
            style: Default::default(),
            cited: Vec::new(),
            id: j.id,
            run: j.run,
            success: true,
            answer: "stale text".into(),
            trace: vec![],
        };
        assert!(h.apply_event(late).unwrap().is_none());
        assert!(h.profile().history.is_empty());
        finish.send(()).unwrap();
        t.join().unwrap();
        drop(h);
        fs::remove_dir_all(dir).unwrap();
    }

    fn seed(h: &mut Harness, provider: Provider, model: &str) {
        let connection = Connection::new(provider, Secret::parse(FAKE.as_bytes().to_vec()).unwrap());
        h.providers.catalogs.push(Catalog {
            connection,
            models: vec![model.into()],
        });
    }

    fn use_chat(h: &mut Harness, provider: Provider) -> Reply {
        h.providers.list(provider, "").unwrap();
        assert_eq!(h.hear("Use cloud chat model one").card, Card::Approval);
        approve(h)
    }

    #[test]
    fn spoken_undo_restores_the_previous_cloud_provider() {
        let dir = store::fixture();
        let mut h = open(&dir);
        seed(&mut h, Provider::OpenAI, "gpt-nano");
        seed(&mut h, Provider::OpenRouter, "router-example");
        let first = use_chat(&mut h, Provider::OpenAI);
        assert!(first.text.contains("OpenAI"), "{}", first.text);
        assert_eq!(
            h.providers.chat.as_ref().unwrap().connection.provider,
            Provider::OpenAI
        );
        let second = use_chat(&mut h, Provider::OpenRouter);
        assert!(
            second.text.contains("Provider changed from") && second.text.contains("OpenRouter"),
            "{}",
            second.text
        );
        assert_eq!(
            h.providers.chat.as_ref().unwrap().connection.provider,
            Provider::OpenRouter
        );
        let back = h.hear("Undo");
        assert!(back.text.starts_with("Back to OpenAI"), "{back:?}");
        assert_eq!(
            h.providers.chat.as_ref().unwrap().connection.provider,
            Provider::OpenAI
        );
        drop(h);
        fs::remove_dir_all(dir).unwrap();
    }

    fn seed_with_key(h: &mut Harness, provider: Provider, model: &str, key: &str) {
        let connection = Connection::new(provider, Secret::parse(key.as_bytes().to_vec()).unwrap());
        h.providers.catalogs.push(Catalog {
            connection,
            models: vec![model.into()],
        });
    }

    fn use_agents(h: &mut Harness, provider: Provider) -> Reply {
        h.providers.list(provider, "").unwrap();
        assert_eq!(h.hear("Use cloud agent model one").card, Card::Approval);
        approve(h)
    }

    #[test]
    fn spoken_undo_restores_local_after_a_cloud_provider() {
        let dir = store::fixture();
        let mut h = open(&dir);
        seed(&mut h, Provider::OpenAI, "gpt-nano");
        use_chat(&mut h, Provider::OpenAI);
        assert!(h.providers.chat.is_some());
        let back = h.hear("undo");
        assert_eq!(back.text, "Back to local.", "{back:?}");
        assert!(h.providers.chat.is_none());
        drop(h);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn spoken_undo_restores_cloud_chat_with_new_generation_and_fresh_conversation() {
        let dir = store::fixture();
        let mut h = open(&dir);
        seed(&mut h, Provider::OpenAI, "gpt-nano");
        use_chat(&mut h, Provider::OpenAI);
        let first_grant = h.providers.chat.as_ref().unwrap().grant;
        let local = h.hear("use local chat");
        assert!(h.providers.chat.is_none(), "{local:?}");
        // Record a local turn while off cloud; undo must open a fresh
        // conversation and bump grant so hosted inference is never wedged.
        h.data().remember_turn(Dialogue {
            request: "local question".into(),
            answer: "local answer".into(),
            ..Default::default()
        });
        assert_eq!(h.profile().recent_chat().len(), 1);
        let back = h.hear("undo");
        assert!(back.text.starts_with("Back to OpenAI"), "{back:?}");
        let restored = h.providers.chat.as_ref().unwrap();
        assert_eq!(restored.connection.provider, Provider::OpenAI);
        assert!(restored.grant > first_grant);
        assert!(h.profile().recent_chat().is_empty());
        drop(h);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn disconnect_sign_out_and_go_offline_purge_undo_routes_and_keys() {
        let dir = store::fixture();
        let mut h = open(&dir);
        let openai_key = "sk-openai-synthetic-test-key-1234";
        let router_key = "sk-router-synthetic-test-key-5678";
        seed_with_key(&mut h, Provider::OpenAI, "gpt-nano", openai_key);
        seed_with_key(&mut h, Provider::OpenRouter, "router-example", router_key);
        use_chat(&mut h, Provider::OpenAI);
        use_chat(&mut h, Provider::OpenRouter);
        // OpenAI sits inside undo_routes while OpenRouter is active.
        assert!(h.providers.contains_key(openai_key));
        assert!(h.providers.contains_key(router_key));
        // Signing out of OpenAI must purge it from catalogs AND undo_routes.
        h.hear("sign out of openai");
        assert!(!h.providers.contains_key(openai_key));
        assert!(h.providers.contains_key(router_key));
        let none = h.hear("undo provider change");
        assert_eq!(none.card, Card::Cloud);
        assert_eq!(none.text, "There is no provider change to undo.");
        assert_eq!(
            h.providers.chat.as_ref().unwrap().connection.provider,
            Provider::OpenRouter
        );
        // Going offline must purge remaining keys and disallow undo resurrection.
        assert_eq!(h.hear("go offline").card, Card::Privacy);
        assert!(!h.providers.contains_key(router_key));
        assert!(h.providers.undo_routes.is_none());
        let none = h.hear("undo the provider change");
        assert_eq!(none.text, "There is no provider change to undo.");
        assert!(h.providers.chat.is_none());
        drop(h);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn contains_key_scans_undo_routes_and_agent_undo_reports_agent_role() {
        let dir = store::fixture();
        let mut h = open(&dir);
        let openai_key = "sk-openai-synthetic-key-aaaa";
        let router_key = "sk-router-synthetic-key-bbbb";
        seed_with_key(&mut h, Provider::OpenAI, "gpt-nano", openai_key);
        seed_with_key(
            &mut h,
            Provider::OpenRouter,
            "anthropic/claude-3.7-sonnet:thinking-very-long-model-id",
            router_key,
        );
        use_chat(&mut h, Provider::OpenAI);
        use_agents(&mut h, Provider::OpenRouter);
        h.hear("use local agents");
        let back = h.hear("undo that");
        assert!(
            back.text.starts_with("Back to OpenRouter") && back.text.contains("for agents"),
            "{back:?}"
        );
        assert_eq!(
            h.providers.chat.as_ref().unwrap().connection.provider,
            Provider::OpenAI
        );
        assert_eq!(
            h.providers.agents.as_ref().unwrap().connection.provider,
            Provider::OpenRouter
        );
        // Verify contains_key() scans undo_routes directly even if catalogs/active are empty.
        h.hear("use local agents");
        h.providers.catalogs.clear();
        h.providers.chat = None;
        h.providers.agents = None;
        assert!(h.providers.contains_key(router_key));
        assert!(!h.providers.contains_key(openai_key));
        drop(h);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn undo_cancels_inflight_cloud_chat_job_and_bumps_generation() {
        let (tx, rx) = mpsc::channel();
        let (finish, release) = mpsc::channel();
        let mut first = true;
        let (c, t) = fixture(
            Provider::OpenAI,
            move |mut s| {
                if first {
                    first = false;
                    catalog(&mut s)
                } else {
                    let _ = read(&mut s);
                    tx.send(()).unwrap();
                    let _ = release.recv_timeout(Duration::from_secs(4));
                }
            },
            2,
        );
        let dir = store::fixture();
        let mut h = open(&dir);
        connect(&mut h, c);
        h.hear("Use cloud chat model one");
        approve(&mut h);
        let grant_before = h.providers.chat.as_ref().unwrap().grant;
        h.hear("What is tomorrow?");
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let back = h.hear("undo");
        assert_eq!(back.text, "Back to local.", "{back:?}");
        assert!(h.providers.chat.is_none());
        assert_eq!(h.profile().jobs[0].status, Status::Cancelled);
        assert!(h.providers.generation >= grant_before);
        finish.send(()).unwrap();
        t.join().unwrap();
        drop(h);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bare_undo_expires_after_window_while_explicit_provider_undo_stays_handled() {
        let dir = store::fixture();
        let mut h = open(&dir);
        // Explicit command returns message even when there is nothing to undo.
        let empty = h.provider_command("undo provider change").unwrap().unwrap();
        assert_eq!(empty.text, "There is no provider change to undo.");
        assert!(h.provider_command("undo").unwrap().is_none());
        assert!(h.provider_command("undo that").unwrap().is_none());

        seed(&mut h, Provider::OpenAI, "gpt-nano");
        use_chat(&mut h, Provider::OpenAI);
        // Expire the 60-second bare-undo window.
        h.providers.undo_routes.as_mut().unwrap().at = Instant::now() - Duration::from_secs(61);
        assert!(h.provider_command("undo").unwrap().is_none());
        assert!(h.provider_command("undo that").unwrap().is_none());
        // Explicit "undo provider change" still works.
        let explicit = h.provider_command("undo provider change").unwrap().unwrap();
        assert_eq!(explicit.text, "Back to local.");
        assert!(h.providers.chat.is_none());
        drop(h);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn openrouter_long_model_names_and_later_pages_keep_facts_view() {
        let dir = store::fixture();
        let mut h = open(&dir);
        let connection = Connection::new(
            Provider::OpenRouter,
            Secret::parse(FAKE.as_bytes().to_vec()).unwrap(),
        );
        let models: Vec<String> = (1..=6)
            .map(|i| format!("anthropic/claude-3.7-sonnet-extended-model-name-{i}"))
            .collect();
        h.providers.catalogs.push(Catalog { connection, models });

        let page1 = h.hear("show openrouter models");
        assert!(matches!(page1.view, View::Facts { ref rows, .. } if rows.len() == 5), "{page1:?}");
        let page2 = h.hear("next cloud models");
        assert!(
            matches!(page2.view, View::Facts { ref rows, .. } if rows.len() == 3 && rows[1].1.starts_with("5. ")),
            "{page2:?}"
        );
        assert_eq!(h.hear("use cloud chat model five").card, Card::Approval);
        approve(&mut h);
        let status = h.hear("provider status");
        assert!(matches!(status.view, View::Facts { .. }), "{status:?}");
        drop(h);
        fs::remove_dir_all(dir).unwrap();
    }
}
