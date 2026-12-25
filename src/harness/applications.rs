//! Direct foreground requests only. A model never receives the installed
//! app list or a way to call the native launcher.
use super::*;
use crate::platform::applications::{App, Outcome, Request as AppRequest, Running};

const LIMIT: usize = 4;
const MAX_COMPOUND: usize = 4;
const CHANGED: &str = "Please ask for an app by name.";

#[derive(Default)]
pub(super) struct Menu {
    names: std::collections::BTreeSet<String>,
    scan: Option<Receiver<std::collections::BTreeSet<String>>>,
    asking: Option<(Instant, u64)>,
    focus: Option<(Instant, u64, Running)>,
    pending: Option<PendingApp>,
    page: Option<Page>,
    queue: std::collections::VecDeque<AppRequest>,
    queue_at: Option<Instant>,
    completed: Vec<String>,
}

struct PendingApp {
    stop: Cancel,
    sent: Instant,
    results: Receiver<Result<Outcome>>,
    inspect: Option<controls::Inspect>,
}
impl Drop for PendingApp {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

struct Page {
    shown: Instant,
    items: Vec<App>,
    offset: usize,
}

impl Menu {
    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }
    pub fn cancel(&mut self) {
        self.pending = None;
    }
    pub fn clear(&mut self) {
        self.dismiss_page();
        self.asking = None;
        self.focus = None;
        self.clear_sequence();
    }
    fn clear_for_step(&mut self) {
        self.dismiss_page();
        self.asking = None;
        self.focus = None;
        if self
            .queue_at
            .is_some_and(|at| at.elapsed() >= Duration::from_secs(90))
        {
            self.clear_sequence();
        }
    }
    pub(super) fn clear_sequence(&mut self) {
        self.queue.clear();
        self.queue_at = None;
        self.completed.clear();
    }
    #[allow(dead_code)]
    fn has_recent(&self, current_turn: u64) -> bool {
        self.focus.as_ref().is_some_and(|(start, turn, _)| {
            start.elapsed() < Duration::from_secs(90)
                && current_turn >= *turn
                && current_turn - *turn <= 1
        })
    }
    pub fn dismiss_page(&mut self) {
        self.cancel();
        self.page = None;
    }
    fn choices(&mut self) -> Result<&mut Page> {
        self.page
            .as_mut()
            .filter(|p| p.shown.elapsed() < Duration::from_secs(90))
            .ok_or(CHANGED.into())
    }
    pub fn page(&mut self, direction: Option<bool>) -> Result<Reply> {
        let page = self.choices()?;
        match direction {
            Some(true) if page.offset + LIMIT >= page.items.len() => {
                return Err(
                    "That's the last app. Say previous apps or find apps for a name.".into(),
                );
            }
            Some(true) => page.offset += LIMIT,
            Some(false) => page.offset = page.offset.saturating_sub(LIMIT),
            None => {}
        }
        let first = page.offset + 1;
        let names = page
            .items
            .iter()
            .skip(page.offset)
            .take(LIMIT)
            .map(|app| app.label.clone())
            .collect::<Vec<_>>();
        let hint = if page.offset + LIMIT < page.items.len() {
            format!("Say “Open app {first}” or “More apps”")
        } else {
            format!("Say “Open app {first}” or “Cancel”")
        };
        let mut text = String::from("Installed apps.");
        for (i, label) in names.iter().enumerate() {
            text.push_str(&format!(" {}. {label}.", first + i));
        }
        text.push(' ');
        text.push_str(&hint);
        let mut r = Reply::new(Card::Desktop, text);
        r.view = View::Apps(FolderPage {
            title: "Applications",
            location: "On this computer".into(),
            total: page.items.len(),
            first,
            names,
            hint,
        });
        if direction.is_some() {
            page.shown = Instant::now();
        }
        Ok(r)
    }
}

pub(crate) fn valid_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 110
        || name.chars().any(char::is_control)
        || name.contains(['/', '\\', ':', ';', '&', '|', '<', '>', '"', '\u{60}', '$'])
        || name.split_whitespace().any(|s| {
            s.starts_with('-')
                || matches!(
                    s,
                    "then" | "and" | "http" | "https" | "sudo" | "run" | "execute"
                )
        })
    {
        return Err(
            "Say the name of one installed app, without a file, link or extra action.".into(),
        );
    }
    Ok(())
}

/// Strip conversational politeness and trailing fillers before matching app
/// open/close requests. Never strips negation words (`dont`, `never`, `not`).
fn clean_polite(line: &str) -> &str {
    let mut s = line.trim();
    for _ in 0..4 {
        let before = s;
        for tail in [
            " right now",
            " for me please",
            " please for me",
            " for me",
            " please",
            " now",
            " in the background",
            " from the background",
        ] {
            if let Some(rest) = s.strip_suffix(tail) {
                s = rest.trim_end();
            }
        }
        for head in [
            "hey ",
            "okay ",
            "ok ",
            "please ",
            "would you mind ",
            "mind ",
            "could you ",
            "can you ",
            "will you ",
            "would you ",
            "go ahead and ",
            "i want you to ",
            "i need you to ",
            "id like you to ",
            "i would like you to ",
            "i want to ",
            "i need to ",
            "id like to ",
            "i would like to ",
            "lets ",
        ] {
            if let Some(rest) = s.strip_prefix(head) {
                s = rest.trim_start();
            }
        }
        if s == before {
            break;
        }
    }
    commands::polite(s)
}

fn clean_app_label(raw: &str) -> &str {
    let mut s = raw.trim();
    for _ in 0..3 {
        let before = s;
        for tail in [" right now", " for me", " please", " now", " in the background", " from the background"] {
            if let Some(rest) = s.strip_suffix(tail) {
                s = rest.trim_end();
            }
        }
        if s == before {
            break;
        }
    }
    let s = s.strip_prefix("the ").unwrap_or(s);
    let s = s
        .strip_prefix("application ")
        .or_else(|| s.strip_prefix("app "))
        .unwrap_or(s);
    if s == "settings app" || s == "settings application" {
        return "system settings";
    }
    s.strip_suffix(" application")
        .or_else(|| s.strip_suffix(" app"))
        .unwrap_or(s)
        .trim()
}

fn is_non_app_switch_target(target: &str) -> bool {
    target.ends_with(" mode")
        || target.ends_with(" tone")
        || target.ends_with(" voice")
        || target.ends_with(" channel")
        || target.ends_with(" theme")
        || target.ends_with(" style")
        || target.ends_with(" profile")
        || target.starts_with("a ")
        || target.starts_with("an ")
        || target.starts_with("my ")
        || target.starts_with("your ")
        || crate::web::Engine::named(target).is_some()
        || matches!(
            target,
            "dark" | "light" | "local" | "cloud" | "offline" | "online" | "smart" | "auto" | "confirm"
        )
}

pub(crate) fn open_request(line: &str) -> Option<&str> {
    let line = clean_polite(line);
    if line.starts_with("open source ") || line.starts_with("open ended ") {
        return None;
    }
    let is_switch = line.starts_with("switch to ") || line.starts_with("switch over to ");
    let name = suffix(
        line,
        &[
            "open up ",
            "opening up ",
            "open ",
            "opening ",
            "launch ",
            "launching ",
            "switch over to ",
            "switch to ",
            "bring up ",
            "bringing up ",
            "pull up ",
            "pulling up ",
            "fire up ",
            "load up ",
            "start the app ",
            "start app ",
            "start up ",
        ],
    )
    .or_else(|| line.strip_prefix("bring ")?.strip_suffix(" to the front"))
    .or_else(|| line.strip_prefix("bring ")?.strip_suffix(" up"))
    .or_else(|| line.strip_prefix("bring ")?.strip_suffix(" back"))
    .or_else(|| line.strip_prefix("pull ")?.strip_suffix(" up"))
    .or_else(|| line.strip_prefix("open ")?.strip_suffix(" up"))
    .or_else(|| line.strip_prefix("start ")?.strip_suffix(" up"))?;
    let cleaned = clean_app_label(name);
    if cleaned.is_empty() || (is_switch && is_non_app_switch_target(cleaned)) {
        return None;
    }
    Some(cleaned)
}

fn known_open_request(line: &str) -> Option<&str> {
    if let Some(app) = open_request(line) {
        return Some(app);
    }
    let plain = clean_polite(line);
    let raw = suffix(plain, &["start ", "activate ", "focus on ", "focus "])?;
    if raw.ends_with(" field") || raw.ends_with(" fields") {
        return None;
    }
    let cleaned = clean_app_label(raw);
    (!cleaned.is_empty()).then_some(cleaned)
}

fn is_close_excluded(query: &str) -> bool {
    matches!(
        query,
        "terminal"
            | "a terminal"
            | "this terminal"
            | "my terminal"
            | "reader"
            | "web reader"
            | "live page"
            | "live browser"
            | "this page"
            | "page"
            | "webpage"
            | "web page"
            | "project"
            | "my project"
            | "this project"
            | "workspace"
            | "my workspace"
            | "this workspace"
            | "input"
            | "terminal input"
            | "browser tab"
            | "tab"
            | "this tab"
            | "current tab"
            | "window"
            | "this window"
            | "current window"
            | "microphone"
            | "mic"
            | "settings"
            | "burnos"
            | "burn os"
            | "computer"
            | "my computer"
            | "this computer"
            | "mac"
            | "my mac"
            | "pc"
            | "my pc"
            | "laptop"
            | "my laptop"
            | "system"
            | "screen"
            | "chat"
            | "conversation"
            | "dictation"
            | "transcription"
            | "typing"
            | "grid"
            | "menu"
            | "panel"
            | "card"
            | "notifications"
            | "website"
            | "this website"
            | "this web page"
            | "this webpage"
            | "live website"
    ) || query.starts_with("terminal ")
        // This runs before inference. Leave stdin requests with the
        // terminal expert even when a speaker says "close the input".
        || ["input", "standard input", "stdin", "console input"]
            .iter()
            .any(|prefix| commands::name_prefix(query, prefix).is_some())
}

fn strip_close_target(raw: &str) -> Option<&str> {
    let mut query = raw.trim();
    for _ in 0..3 {
        let before = query;
        for tail in [
            " right now",
            " for me",
            " please",
            " now",
            " in the background",
            " from the background",
        ] {
            if let Some(rest) = query.strip_suffix(tail) {
                query = rest.trim_end();
            }
        }
        if query == before {
            break;
        }
    }
    let query = query.strip_prefix("the ").unwrap_or(query);
    if is_close_excluded(query) {
        return None;
    }
    let query = query
        .strip_prefix("app ")
        .or_else(|| query.strip_prefix("application "))
        .unwrap_or(query);
    let query = query
        .strip_suffix(" application")
        .or_else(|| query.strip_suffix(" app"))
        .or_else(|| query.strip_suffix(" windows"))
        .or_else(|| query.strip_suffix(" window"))
        .or_else(|| query.strip_suffix(" program"))
        .unwrap_or(query)
        .trim();
    if query.is_empty() || is_close_excluded(query) {
        return None;
    }
    Some(query)
}

fn is_non_app_close_idiom(target: &str) -> bool {
    if matches!(
        target,
        "front door"
            | "door"
            | "call"
            | "call right"
            | "two birds"
            | "time"
            | "deal"
            | "gap"
            | "loop"
            | "book"
            | "eyes"
            | "mouth"
            | "up"
            | "down"
            | "off"
            | "on"
            | "it down"
            | "the deal"
            | "the gap"
            | "the loop"
            | "the book"
    ) {
        return true;
    }
    if target.starts_with("two birds") || target.starts_with("call ") {
        return true;
    }
    let words: Vec<&str> = target.split_whitespace().collect();
    if words.len() > 3 {
        return true;
    }
    if words.iter().any(|w| {
        matches!(
            *w,
            "means" | "mean" | "right" | "why" | "how" | "what" | "does" | "do" | "with" | "from"
                | "about" | "into" | "because" | "when" | "where"
        )
    }) {
        return true;
    }
    false
}

fn is_non_modal_question(raw: &str) -> bool {
    let trimmed = raw.trim();
    if !trimmed.ends_with('?') {
        return false;
    }
    let lower = normal(trimmed);
    let mut s = lower.as_str();
    for lead in ["hey burnos ", "hey burn os ", "burnos ", "burn os ", "hey ", "okay ", "ok ", "please "] {
        if let Some(rest) = s.strip_prefix(lead) {
            s = rest.trim_start();
        }
    }
    ![
        "can you ",
        "could you ",
        "would you ",
        "will you ",
        "would you mind ",
        "do you mind ",
        "mind ",
    ]
    .iter()
    .any(|m| s.starts_with(m))
}

fn parse_close_clause<'a>(plain: &'a str, known: &impl Fn(&str) -> bool) -> Option<&'a str> {
    let plain = clean_polite(plain);
    let direct = suffix(
        plain,
        &[
            "close down ",
            "close out of ",
            "close out ",
            "close ",
            "closing down ",
            "closing out of ",
            "closing ",
            "quit out of ",
            "quit ",
            "quitting ",
            "exit out of ",
            "exit ",
            "exiting ",
            "shut down ",
            "shutting down ",
            "kill ",
            "killing ",
            "force close ",
            "force quit ",
            "terminate ",
        ],
    )
    .or_else(|| plain.strip_prefix("shut ")?.strip_suffix(" down"))
    .or_else(|| plain.strip_prefix("close ")?.strip_suffix(" down"))
    .or_else(|| plain.strip_prefix("shut ")?.strip_suffix(" off"))
    .or_else(|| plain.strip_prefix("shut "));
    if let Some(raw) = direct {
        let target = strip_close_target(raw)?;
        if !known(target) && is_non_app_close_idiom(target) {
            return None;
        }
        return Some(target);
    }
    // Only treat ambiguous verbs ("stop", "turn off") as app close when
    // the named target is a known installed app on this machine.
    let raw = suffix(plain, &["stop ", "turn off "])?;
    let target = strip_close_target(raw)?;
    known(target).then_some(target)
}

#[allow(dead_code)]
pub(crate) fn close_request(line: &str) -> Option<String> {
    let normalized = normal(line);
    let target = parse_close_clause(&normalized, &|_| false)?;
    if matches!(target, "it" | "this" | "that" | "that one" | "this one")
        || valid_name(target).is_err()
    {
        return None;
    }
    Some(target.to_owned())
}

fn is_multistep_non_app(name: &str) -> bool {
    if !(name.contains(" and ") || name.contains(" then ")) {
        return false;
    }
    !name.chars().any(char::is_control)
        && !name.contains(['/', '\\', ':', ';', '&', '|', '<', '>', '"', '\u{60}', '$'])
        && !name
            .split_whitespace()
            .any(|s| s.starts_with('-') || matches!(s, "http" | "https" | "sudo"))
}

fn looks_like_non_app_action(clause: &str) -> bool {
    matches!(
        clause.split_whitespace().next(),
        Some(
            "write"
                | "send"
                | "run"
                | "execute"
                | "calculate"
                | "compute"
                | "type"
                | "enter"
                | "click"
                | "search"
                | "look"
                | "find"
                | "read"
                | "show"
                | "list"
                | "tell"
                | "check"
                | "make"
                | "create"
                | "add"
                | "save"
                | "go"
                | "visit"
                | "turn"
                | "set"
                | "put"
                | "move"
                | "press"
                | "scroll"
                | "play"
                | "pause"
                | "ask"
                | "get"
                | "take"
                | "start"
                | "stop"
                | "delete"
                | "remove"
                | "clear"
                | "copy"
                | "paste"
                | "focus"
                | "fill"
        )
    )
}

fn split_compound_clauses(plain: &str) -> Vec<&str> {
    let mut parts = vec![plain];
    for sep in [" and then ", " then ", " and "] {
        let mut next = Vec::with_capacity(parts.len() + 1);
        for part in parts {
            for piece in part.split(sep) {
                let piece = piece.trim();
                if !piece.is_empty() {
                    next.push(piece);
                }
            }
        }
        parts = next;
    }
    parts
}

fn parse_compound_apps(
    plain: &str,
    known: &impl Fn(&str) -> bool,
) -> Option<Vec<AppRequest>> {
    if controls::split(plain).1.is_some() {
        return None;
    }
    let clauses = split_compound_clauses(plain);
    if !(2..=MAX_COMPOUND).contains(&clauses.len()) {
        return None;
    }
    let mut steps = Vec::with_capacity(clauses.len());
    let mut last_was_close = false;
    for (idx, raw_clause) in clauses.into_iter().enumerate() {
        let clause = clean_polite(raw_clause);
        if let Some(target) = parse_close_clause(clause, known) {
            if matches!(target, "it" | "this" | "that" | "that one" | "this one")
                || valid_name(target).is_err()
            {
                return None;
            }
            steps.push(AppRequest::PrepareClose {
                wanted: target.to_owned(),
                reference: None,
            });
            last_was_close = true;
            continue;
        }
        if let Some(app) = known_open_request(clause) {
            if matches!(
                app,
                "terminal"
                    | "settings"
                    | "a terminal"
                    | "another terminal"
                    | "new terminal"
                    | "tab"
                    | "a tab"
                    | "new tab"
                    | "a new tab"
                    | "browser tab"
            ) || app.contains('.')
                || app.starts_with("folder ")
                || app.starts_with("directory ")
                || app.starts_with("file ")
                || app.starts_with("a folder ")
                || app.starts_with("a file ")
                || valid_name(app).is_err()
            {
                return None;
            }
            steps.push(AppRequest::Open(app.to_owned()));
            last_was_close = false;
            continue;
        }
        // Implied repeated verb on subsequent clauses (e.g. "close Safari and Slack",
        // or "open Notes and Calculator" when Calculator is known).
        if idx == 0 || looks_like_non_app_action(clause) || clause.split_whitespace().count() > 4 {
            return None;
        }
        if last_was_close {
            let target = strip_close_target(clause)?;
            if matches!(target, "it" | "this" | "that" | "that one" | "this one")
                || valid_name(target).is_err()
            {
                return None;
            }
            steps.push(AppRequest::PrepareClose {
                wanted: target.to_owned(),
                reference: None,
            });
        } else {
            let app = clean_app_label(clause);
            if !known(app) || valid_name(app).is_err() {
                return None;
            }
            steps.push(AppRequest::Open(app.to_owned()));
        }
    }
    Some(steps)
}

fn display_wanted(wanted: &str) -> String {
    let trimmed = wanted.trim();
    if trimmed.is_empty() {
        return "That app".into();
    }
    if trimmed
        .chars()
        .all(|c| !c.is_ascii_uppercase())
    {
        let mut chars = trimmed.chars();
        if let Some(first) = chars.next() {
            return format!("{}{}", first.to_uppercase(), chars.as_str());
        }
    }
    trimmed.to_owned()
}

fn is_app_list_request(plain: &str) -> bool {
    matches!(
        plain,
        "show apps"
            | "show my apps"
            | "show all apps"
            | "show me my apps"
            | "show installed apps"
            | "show running apps"
            | "list apps"
            | "list my apps"
            | "list installed apps"
            | "list applications"
            | "show applications"
            | "what apps can you open"
            | "what apps do i have"
            | "what apps are installed"
            | "what apps are running"
    )
}

/// App identity is a narrow OS query. It never opens the window tree
/// or reads a document title, selected text or the clipboard.
fn foreground_query(plain: &str) -> bool {
    let plain = plain.strip_prefix("tell me ").unwrap_or(plain);
    let plain = plain
        .strip_suffix(" right now")
        .or_else(|| plain.strip_suffix(" at the moment"))
        .unwrap_or(plain);
    let normalized = plain
        .replace("application", "app")
        .replace("program", "app")
        .replace("front most", "frontmost");
    let line = normalized
        .strip_prefix("which ")
        .or_else(|| normalized.strip_prefix("what "))
        .or_else(|| normalized.strip_prefix("whats "))
        .unwrap_or(&normalized);
    let line = line.strip_prefix("is ").unwrap_or(line);
    let line = line
        .strip_prefix("the ")
        .or_else(|| line.strip_prefix("my "))
        .unwrap_or(line);
    matches!(
        line,
        "app is frontmost"
            | "app is open"
            | "app is active"
            | "app is currently active"
            | "app is in front"
            | "app is in focus"
            | "app is in the foreground"
            | "app am i in"
            | "app am i using"
            | "app do i have open"
            | "current app"
            | "active app"
            | "foreground app"
            | "frontmost app"
            | "app in front"
            | "app is focused"
            | "in the foreground"
    )
}

impl Harness {
    /// Names only, scoped to this process. Never use a stale index to
    /// launch an application or place its contents in a model prompt.
    pub(crate) fn index_applications(&mut self) {
        if self.desktop.preview_only || self.applications.scan.is_some() {
            return;
        }
        let Some(launcher) = self.desktop.launcher else {
            return;
        };
        let (tx, rx) = mpsc::sync_channel(1);
        if std::thread::Builder::new()
            .name("BurnOS local app names".into())
            .spawn(move || {
                if let Ok(Outcome::Choices(items)) =
                    launcher(AppRequest::Find(String::new()), &AtomicBool::new(false))
                {
                    let mut names = std::collections::BTreeSet::new();
                    for item in items {
                        let norm = normal(&item.label);
                        let compact = crate::platform::applications::name(&item.label);
                        let canon = crate::platform::applications::canonical(&compact).to_owned();
                        let sound = crate::platform::applications::phonetic(&compact);
                        names.insert(norm);
                        names.insert(compact);
                        names.insert(canon);
                        if !sound.is_empty() {
                            names.insert(format!("ph:{sound}"));
                        }
                    }
                    let _ = tx.send(names);
                }
            })
            .is_ok()
        {
            self.applications.scan = Some(rx);
        }
    }

    pub(super) fn ask_app_name(&mut self) -> Reply {
        self.applications.clear();
        self.applications.asking = Some((Instant::now(), self.memory.turn));
        if self.applications.names.is_empty() {
            self.index_applications();
        }
        Reply::new(
            Card::Desktop,
            "Which app would you like to open? Say its name.",
        )
    }

    #[allow(dead_code)]
    pub(crate) fn has_recent_app(&self) -> bool {
        self.applications.has_recent(self.memory.turn)
    }

    #[allow(dead_code)]
    pub(crate) fn close_for_task(&mut self, app: String) -> Result<Reply> {
        valid_name(&app)?;
        self.launch(AppRequest::CloseNamed {
            wanted: app,
            reference: None,
        })
    }

    fn remember_app(&mut self, front: Running) {
        if front.born != 0 && !front.image.is_empty() {
            self.applications.focus = Some((Instant::now(), self.memory.turn, front));
        }
    }

    #[cfg(test)]
    pub(super) fn app_scope(&mut self, line: &str) -> Result<Option<Reply>> {
        self.app_scope_with_raw(line, line)
    }

    pub(super) fn app_scope_with_raw(&mut self, line: &str, raw: &str) -> Result<Option<Reply>> {
        let plain = clean_polite(line);
        if let Some(rx) = self.applications.scan.as_ref() {
            let received = if self.applications.asking.is_some() && self.applications.names.is_empty()
            {
                rx.recv_timeout(Duration::from_millis(200))
                    .map_err(|e| match e {
                        mpsc::RecvTimeoutError::Timeout => mpsc::TryRecvError::Empty,
                        mpsc::RecvTimeoutError::Disconnected => mpsc::TryRecvError::Disconnected,
                    })
            } else {
                rx.try_recv()
            };
            match received {
                Ok(items) => {
                    self.applications.names = items;
                    self.applications.scan = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => self.applications.scan = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        let known = |name: &str| {
            let compact = crate::platform::applications::name(name);
            let canon = crate::platform::applications::canonical(&compact);
            let aliased = crate::platform::applications::canonical_alias(&compact);
            let sound = crate::platform::applications::phonetic(&compact);
            self.applications.names.contains(name)
                || self.applications.names.contains(&compact)
                || self.applications.names.contains(canon)
                || aliased.is_some_and(|a| self.applications.names.contains(a))
                || (!sound.is_empty() && self.applications.names.contains(&format!("ph:{sound}")))
        };
        if is_app_list_request(plain) {
            return Ok(Some(self.ask_app_name()));
        }
        if let Some((start, turn)) = self.applications.asking.take()
            && start.elapsed() < Duration::from_secs(25)
            && turn + 1 == self.memory.turn
            && known(plain)
            && valid_name(plain).is_ok()
        {
            return self.launch(AppRequest::Open(plain.to_owned())).map(Some);
        }
        if let Some(steps) = parse_compound_apps(plain, &known) {
            return self.launch_sequence(steps).map(Some);
        }
        if let Some(app) = known_open_request(plain)
            && (known(app) || app == "system settings")
            && !matches!(
                app,
                "terminal" | "settings" | "a terminal" | "another terminal" | "new terminal"
            )
            && valid_name(app).is_ok()
        {
            return self.launch(AppRequest::Open(app.to_owned())).map(Some);
        }
        if foreground_query(plain) {
            return self.launch(AppRequest::Foreground).map(Some);
        }
        let Some(query) = parse_close_clause(plain, &known) else {
            return Ok(None);
        };
        if is_non_modal_question(raw) && !known(query) {
            return Ok(None);
        }
        let (wanted, reference) =
            if matches!(query, "it" | "this" | "that" | "that one" | "this one") {
                let Some((_, _, prior)) =
                    self.applications.focus.take().filter(|(start, turn, ..)| {
                        start.elapsed() < Duration::from_secs(90)
                            && self.memory.turn >= *turn
                            && self.memory.turn - *turn <= 1
                    })
                else {
                    return Ok(Some(Reply::new(
                        Card::Desktop,
                        "Which app do you want me to close?",
                    )));
                };
                (prior.label.clone(), Some(prior))
            } else {
                if is_multistep_non_app(query) {
                    return Ok(None);
                }
                valid_name(query)?;
                (query.to_owned(), None)
            };
        self.launch(AppRequest::PrepareClose { wanted, reference })
            .map(Some)
    }

    pub(super) fn application_command(&mut self, line: &str) -> Result<Option<Reply>> {
        let plain = clean_polite(line);
        let (plain, inspect) = controls::split(plain);
        let request = if is_app_list_request(plain) {
            return Ok(Some(self.ask_app_name()));
        } else if matches!(plain, "more apps" | "next apps" | "previous apps") {
            return self
                .applications
                .page(Some(plain != "previous apps"))
                .map(Some);
        } else if let Some(q) = suffix(
            plain,
            &[
                "find apps for ",
                "find application ",
                "search apps for ",
                "find app ",
            ],
        ) {
            AppRequest::Find(q.to_owned())
        } else if let Some(name) = open_request(plain) {
            if is_multistep_non_app(name) {
                return Ok(None);
            }
            valid_name(name)?;
            if let Some(n) = number(name.trim_start_matches("number "))
                && (plain.contains("app ") || plain.contains("application "))
            {
                let page = self.applications.choices()?;
                let i = (n as usize)
                    .checked_sub(1)
                    .filter(|i| *i >= page.offset && *i < page.offset + LIMIT)
                    .ok_or(CHANGED)?;
                AppRequest::Select(page.items.get(i).ok_or(CHANGED)?.clone())
            } else {
                AppRequest::Open(name.to_owned())
            }
        } else {
            return Ok(None);
        };
        let inspect =
            inspect.filter(|_| matches!(&request, AppRequest::Open(_) | AppRequest::Select(_)));
        self.launch_with(request, inspect).map(Some)
    }

    fn launch_sequence(&mut self, mut steps: Vec<AppRequest>) -> Result<Reply> {
        let mut iter = steps.drain(..);
        let Some(first) = iter.next() else {
            return Err("Say the name of an app.".into());
        };
        let rest: std::collections::VecDeque<AppRequest> = iter.collect();
        let reply = self.launch(first)?;
        if !rest.is_empty() {
            self.applications.queue = rest;
            self.applications.queue_at = Some(Instant::now());
        }
        Ok(reply)
    }

    pub(super) fn launch_with(
        &mut self,
        request: AppRequest,
        inspect: Option<controls::Inspect>,
    ) -> Result<Reply> {
        let r = self.launch(request)?;
        if let Some(pending) = self.applications.pending.as_mut() {
            pending.inspect = inspect;
        }
        Ok(r)
    }

    pub(super) fn launch(&mut self, request: AppRequest) -> Result<Reply> {
        let keep_sequence = matches!(request, AppRequest::Close(_));
        self.launch_inner(request, keep_sequence)
    }

    fn launch_inner(&mut self, request: AppRequest, keep_sequence: bool) -> Result<Reply> {
        let message = match &request {
            AppRequest::Visit(_) => "Opening in your browser…",
            AppRequest::Foreground => "Checking the active app…",
            AppRequest::PrepareClose { .. }
            | AppRequest::CloseNamed { .. }
            | AppRequest::Close(_) => "Checking the app before closing…",
            _ => "Checking installed apps…",
        };
        self.stop_chat()?;
        self.desktop.clear();
        #[cfg(any(windows, test))]
        self.clear_windows_agent();
        if keep_sequence {
            self.applications.clear_for_step();
        } else {
            self.applications.clear();
        }
        let is_close = matches!(
            &request,
            AppRequest::PrepareClose { .. }
                | AppRequest::CloseNamed { .. }
                | AppRequest::Close(_)
        );
        let preview_msg = if is_close {
            "Preview only. Nothing closed."
        } else {
            "Preview only. Nothing opened."
        };
        let launcher = self
            .desktop
            .launcher
            .filter(|_| !self.desktop.preview_only)
            .ok_or(preview_msg)?;
        let stop = Cancel::default();
        let cancel = stop.clone();
        let (tx, results) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("BurnOS application".into())
            .spawn(move || {
                let result = launcher(request, &cancel);
                let _ = tx.send(result);
            })?;
        self.applications.pending = Some(PendingApp {
            stop,
            sent: Instant::now(),
            inspect: None,
            results,
        });
        Ok(Reply::silent(Card::Desktop, message))
    }

    fn finish_or_advance(&mut self, summary: String) -> Result<Option<Reply>> {
        if let Some(next) = self.applications.queue.pop_front() {
            self.applications.completed.push(summary);
            self.launch_inner(next, true)?;
            return Ok(None);
        }
        let message = if self.applications.completed.is_empty() {
            summary
        } else {
            self.applications.completed.push(summary);
            let combined = self.applications.completed.join(" ");
            self.applications.clear_sequence();
            combined
        };
        Ok(Some(Reply::new(Card::Desktop, message)))
    }

    pub(super) fn poll_applications(&mut self) -> Result<Option<Reply>> {
        let Some(pending) = self.applications.pending.as_ref() else {
            return Ok(None);
        };
        if self.input_off || self.muted || !self.awake || self.dictating || self.has_pending() {
            self.applications.clear();
            return Ok(None);
        }
        let result = match pending.results.try_recv() {
            Ok(res) => res,
            Err(mpsc::TryRecvError::Empty) if pending.sent.elapsed() < Duration::from_secs(15) => {
                return Ok(None);
            }
            _ => Err("No confirmation from the desktop. Check the app window.".into()),
        };
        let inspect = pending.inspect.clone();
        self.applications.clear_for_step();
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(err) => {
                self.applications.clear_sequence();
                return Err(err);
            }
        };
        match outcome {
            Outcome::Front(front) => {
                let message = format!("{} is in front.", front.label);
                self.remember_app(front);
                self.applications.clear_sequence();
                Ok(Some(Reply::new(Card::Desktop, message)))
            }
            Outcome::ReviewClose(target) => {
                let message = target.review();
                let reply = self.review(Action::CloseApp(target), message);
                // If approval mode executed CloseApp immediately inside review(),
                // stay busy until the close worker finishes and advances any queue.
                if self.applications.busy() {
                    return Ok(None);
                }
                Ok(Some(reply))
            }
            Outcome::Closed(name) => {
                let suffix = if cfg!(windows) { " window" } else { "" };
                let message = format!("Closed {name}{suffix}.");
                self.verify_computer(message.clone());
                self.finish_or_advance(message)
            }
            Outcome::NotRunning(wanted) => {
                let message = format!("{} isn't running.", display_wanted(&wanted));
                self.verify_computer(message.clone());
                self.finish_or_advance(message)
            }
            Outcome::CloseChoices(items) => {
                self.applications.clear_sequence();
                let labels: Vec<String> = items
                    .into_iter()
                    .take(LIMIT)
                    .map(|app| app.label)
                    .collect();
                let message = if labels.is_empty() {
                    "Which app do you want me to close?".into()
                } else {
                    format!(
                        "Several running apps match: {}. Say which one to close.",
                        labels.join(", ")
                    )
                };
                Ok(Some(Reply::new(Card::Desktop, message)))
            }
            Outcome::Unconfirmed(label, pid) => {
                if let (Some(pid), Some(check)) = (pid, inspect) {
                    self.applications.clear_sequence();
                    return Ok(Some(self.inspect_later(pid, check, true)));
                }
                // No receipt. poll_computer records uncertainty for a delegated launch.
                let message = format!(
                    "I asked the desktop to open {label}, but I couldn't confirm it was in front."
                );
                self.finish_or_advance(message)
            }
            Outcome::Opened(label, activated) => {
                let had_activated = activated.is_some();
                let pid = activated.as_ref().map(|front| front.pid);
                let verified = activated
                    .as_ref()
                    .is_some_and(|front| front.matches(&label));
                if let Some(front) = activated.filter(|front| front.matches(&label)) {
                    self.remember_app(front);
                }
                if let Some(check) = inspect {
                    self.applications.clear_sequence();
                    if let Some(pid) = pid {
                        return Ok(Some(self.inspect_later(pid, check, true)));
                    }
                    return Ok(Some(Reply::new(
                        Card::Desktop,
                        format!(
                            "Opening {label}. I couldn't verify the new window. Say show controls once it's in front."
                        ),
                    )));
                }
                let result = if verified {
                    self.verify_computer("The requested app was observed in front.".into());
                    format!("{label} is in front.")
                } else {
                    if !had_activated {
                        self.verify_computer(format!("Opened {label}."));
                    }
                    format!("Opening {label}.")
                };
                self.finish_or_advance(result)
            }
            Outcome::Choices(items) => {
                self.applications.clear_sequence();
                if items.len() > LIMIT {
                    return Ok(Some(self.ask_app_name()));
                }
                self.applications.page = Some(Page {
                    shown: Instant::now(),
                    items,
                    offset: 0,
                });
                self.applications.page(None).map(Some)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::{Desktop, Detached};
    use crate::platform::applications::resolve;
    use std::fs;

    fn fake(request: AppRequest, stop: &AtomicBool) -> Result<Outcome> {
        let list = [
            "Discord",
            "Discord Beta",
            "Grok Bot",
            "Notes",
            "Maps",
            "Spotify",
            "Visual Studio Code",
        ]
        .into_iter()
        .map(|s| {
            (
                App {
                    label: s.into(),
                    key: format!("id-{s}"),
                },
                s,
            )
        })
        .collect();
        resolve(request, list, stop, |target| {
            assert!(matches!(target, "Discord" | "Grok Bot" | "Visual Studio Code"));
            Ok(Some(Running::inspection_only(42)))
        })
    }
    fn hear(h: &mut Harness, line: &str) -> Reply {
        let mut r = h.hear(line);
        let start = Instant::now();
        while h.busy() {
            if let Some(end) = h.poll() {
                r = end;
            }
            assert!(start.elapsed() < Duration::from_secs(4));
            std::thread::yield_now();
        }
        r
    }
    #[test]
    #[ignore = "requires packaged intent encoder and head"]
    fn discussion_does_not_invite_a_tool_just_because_its_topic_matches() -> Result<()> {
        let dir = crate::store::fixture();
        let models = PathBuf::from(std::env::var_os("BURNOS_MODELS").ok_or("BURNOS_MODELS")?);
        let mut h = Harness::open(
            &dir,
            models.join("missing"),
            None,
            Desktop::new(Detached, false).with_launcher(fake),
        )?;
        // The intent head alone selects work, click, launch, test, delegate
        // and file search for these questions and statements.
        for line in [
            "My telescope is named Comet.",
            "Suggest a case for the telescope.",
            "My favorite camera is a Nikon.",
            "I could use some help coming up with a name for a song.",
            "My name is Test.",
            "What's the best way to get through this essay?",
            "I need a recommendation for a laptop.",
            "Why does orange juice taste bad after brushing your teeth?",
        ] {
            let r = h.hear(line);
            assert_eq!(r.card, Card::Caption, "{line} {r:?}");
            assert!(h.talking() && !h.has_pending(), "{line} {r:?}");
            h.hard_stop();
        }
        assert!(h.profile().jobs.iter().all(|j| j.role == Role::Talk));
        assert!(h.replay_router.get().is_some_and(Option::is_some));
        drop(h);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn closing_standard_input_never_proposes_quitting_an_application() -> Result<()> {
        let dir = crate::store::fixture();
        let mut h = Harness::open(&dir, dir.join("absent"), None, Desktop::new(Detached, true))?;
        for input in [
            "can you close the input on that program",
            "close stdin",
            "close standard input in terminal two",
            "close the input stream",
            "close input for terminal 2",
        ] {
            assert!(h.app_scope(input)?.is_none(), "{input}");
        }
        assert!(h.app_scope("close activity monitor").is_err());
        drop(h);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    #[ignore = "requires packaged intent encoder and head"]
    fn learned_goals_reach_the_launcher_workspace_and_two_workers() -> Result<()> {
        let dir = crate::store::fixture();
        let models = PathBuf::from(std::env::var_os("BURNOS_MODELS").ok_or("BURNOS_MODELS")?);
        let mut h = Harness::open(
            &dir,
            models.join("qwen3.gguf"),
            None,
            Desktop::new(Detached, false).with_launcher(fake),
        )?;
        for sentence in [
            "Would you mind pulling Discord up real quick?",
            "I need to get back into Discord.",
            "Open Discord.",
            "Could you bring up Discord for me?",
        ] {
            let reply = hear(&mut h, sentence);
            assert_eq!(reply.spoken, "Opening Discord.", "{sentence} {reply:?}");
        }
        assert_eq!(hear(&mut h, "Don't open Discord.").card, Card::Caption);
        assert!(h.profile().jobs.is_empty());
        let r = hear(&mut h, "Let me know what branch we're currently on.");
        assert!(r.text.contains("git branch --show-current"), "{r:?}");
        assert!(matches!(
            h.pending.as_ref().map(|p| &p.action),
            Some(Action::Execute(..))
        ));
        hear(&mut h, "cancel");
        let tests = "Can you run through the tests to see if anything breaks?";
        let r = hear(&mut h, tests);
        assert!(matches!(r.view, View::Question { .. }), "{r:?}");
        let r = hear(&mut h, "The first one.");
        assert!(r.text.contains("cargo test --locked"), "{r:?}");
        hear(&mut h, "cancel");
        fs::write(h.workspace.join("Cargo.toml"), "")?;
        let r = hear(&mut h, tests);
        assert!(r.text.contains("cargo test --locked"), "{r:?}");
        hear(&mut h, "cancel");
        let r = hear(&mut h, "Can you get another agent to list the files?");
        let job = h.profile().jobs.last().expect("background job");
        assert!(
            job.direct && job.status == Status::Finished && job.result.contains("Cargo.toml"),
            "{r:?} {job:?}"
        );
        let r = hear(
            &mut h,
            "Have one agent list the files and another count the files",
        );
        assert_eq!(r.card, Card::Approval, "{r:?}");
        assert_eq!(h.profile().jobs.len(), 1);
        let approval = h.pending.as_ref().unwrap().words.clone();
        let r = hear(&mut h, &approval);
        let [_, a, b] = &h.profile().jobs[..] else {
            panic!("{r:?}")
        };
        assert!(
            a.batch.is_some()
                && a.batch == b.batch
                && a.result.contains("Cargo.toml")
                && b.result == "1 visible file.",
            "{r:?} {a:?} {b:?}"
        );
        drop(h);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn direct_close_and_it_keep_the_application_identity_through_approval() -> Result<()> {
        fn activity(request: AppRequest, _: &AtomicBool) -> Result<Outcome> {
            let running = Running {
                label: "Activity Monitor".into(),
                pid: 751,
                born: 321,
                image: "test-utility".into(),
                #[cfg(windows)]
                window: 5,
            };
            Ok(match request {
                AppRequest::Open(name) => {
                    assert!(running.matches(&name));
                    Outcome::Opened(running.label.clone(), Some(running))
                }
                AppRequest::Foreground => Outcome::Front(running),
                AppRequest::PrepareClose { wanted, reference } => {
                    assert!(running.matches(&wanted));
                    if let Some(prior) = reference {
                        assert_eq!(prior, running);
                    }
                    Outcome::ReviewClose(running)
                }
                AppRequest::Close(expected) => {
                    assert_eq!(expected, running);
                    Outcome::Closed(running.label)
                }
                _ => panic!("unexpected app action"),
            })
        }
        let dir = crate::store::fixture();
        let mut h = Harness::open(
            &dir,
            dir.join("absent"),
            None,
            Desktop::new(Detached, false).with_launcher(activity),
        )?;
        assert!(hear(&mut h, "Close it.").text.contains("Which app"));
        for (state, operation) in [
            ("Open Activity Monitor.", "Close it."),
            ("What app is open?", "Close Activity Monitor."),
            ("What app is frontmost?", "Close it."),
        ] {
            let seen = hear(&mut h, state);
            assert!(
                seen.card == Card::Desktop && seen.text.contains("Activity Monitor"),
                "{state} {seen:?}"
            );
            let review = hear(&mut h, operation);
            assert!(
                review.card == Card::Approval && review.text.contains("Activity Monitor"),
                "{operation} {review:?}"
            );
            let token = h.pending.as_ref().unwrap().words.clone();
            let outcome = hear(&mut h, &token);
            assert!(
                outcome.card == Card::Desktop
                    && outcome.text.starts_with("Closed Activity Monitor"),
                "{outcome:?}"
            );
            assert!(h.profile().jobs.is_empty());
            assert!(hear(&mut h, "Close it.").text.contains("Which app"));
        }
        drop(h);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn discovery_does_not_broadcast_the_app_inventory() -> Result<()> {
        let dir = crate::store::fixture();
        let mut h = Harness::open(
            &dir,
            dir.join("absent"),
            None,
            Desktop::new(Detached, false).with_launcher(fake),
        )?;
        let r = hear(&mut h, "Show apps");
        assert!(
            !r.text.contains("Discord") && !matches!(r.view, View::Apps(_)),
            "{r:?}"
        );
        assert!(!h.has_pending() && h.profile().jobs.is_empty());
        assert_eq!(hear(&mut h, "Open app one").card, Card::Error);
        drop(h);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn open_discord_bypasses_chat_and_partial_matches_require_a_choice() -> Result<()> {
        let dir = crate::store::fixture();
        let mut h = Harness::open(
            &dir,
            dir.join("absent"),
            None,
            Desktop::new(Detached, false).with_launcher(fake),
        )?;
        for s in [
            "Open Discord.",
            "Can you open Discord?",
            "Open up Discord.",
            "Switch to Dis cord.",
            "Launch the Discord app.",
        ] {
            assert_eq!(hear(&mut h, s).spoken, "Opening Discord.");
        }
        assert!(matches!(hear(&mut h, "Open Disco").view, View::Apps(_)));
        assert_eq!(hear(&mut h, "Open app one").spoken, "Opening Discord.");
        assert_eq!(hear(&mut h, "Open app one").card, Card::Error);
        assert_eq!(
            hear(&mut h, "Open VS Code").spoken,
            "Opening Visual Studio Code."
        );
        assert_eq!(hear(&mut h, "Open Groc Bot.").spoken, "Opening Grok Bot.");
        assert_eq!(hear(&mut h, "Open GrokBot.").spoken, "Opening Grok Bot.");
        assert!(matches!(hear(&mut h, "Open Spotfy").view, View::Apps(_)));
        assert_eq!(hear(&mut h, "Show apps").card, Card::Desktop);
        assert_eq!(hear(&mut h, "More apps").card, Card::Error);
        assert_eq!(hear(&mut h, "Open app six").card, Card::Error);
        for unsupported in [
            "Open ../Discord",
            "Launch https://example.com",
            "Open Discord --test",
            "Open missing",
        ] {
            assert_eq!(hear(&mut h, unsupported).card, Card::Error);
        }
        assert!(valid_name("discord and send a message").is_err());
        assert_eq!(hear(&mut h, "Open a terminal").card, Card::Terminal);
        assert_eq!(hear(&mut h, "Open settings").card, Card::Settings);
        assert!(h.profile().history.is_empty() && h.profile().jobs.is_empty());
        drop(h);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn h7_post_show_apps_followup_accepts_aliases_and_phonetics() -> Result<()> {
        let dir = crate::store::fixture();
        let mut h = Harness::open(
            &dir,
            dir.join("absent"),
            None,
            Desktop::new(Detached, false).with_launcher(fake),
        )?;
        let ask = hear(&mut h, "Show apps");
        assert_eq!(ask.card, Card::Desktop);
        std::thread::sleep(std::time::Duration::from_millis(40));
        let r = hear(&mut h, "VS Code");
        assert_eq!(
            r.spoken, "Opening Visual Studio Code.",
            "Post-'Show apps' follow-up alias 'VS Code' should open app: {r:?}"
        );
        let ask2 = hear(&mut h, "Show apps");
        assert_eq!(ask2.card, Card::Desktop);
        let r2 = hear(&mut h, "Groc Bot");
        assert_eq!(
            r2.spoken, "Opening Grok Bot.",
            "Post-'Show apps' follow-up phonetic 'Groc Bot' should open app: {r2:?}"
        );
        drop(h);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn natural_close_and_open_verbs_strip_fillers_and_hand_off_multistep() -> Result<()> {
        fn multi(request: AppRequest, _: &AtomicBool) -> Result<Outcome> {
            let apps = [
                Running {
                    label: "Safari".into(),
                    pid: 801,
                    born: 101,
                    image: "/System/Cryptexes/App/System/Applications/Safari.app".into(),
                    #[cfg(windows)]
                    window: 1,
                },
                Running {
                    label: "TextEdit".into(),
                    pid: 802,
                    born: 102,
                    image: "/System/Applications/TextEdit.app".into(),
                    #[cfg(windows)]
                    window: 2,
                },
                Running {
                    label: "Calculator".into(),
                    pid: 803,
                    born: 103,
                    image: "/System/Applications/Calculator.app".into(),
                    #[cfg(windows)]
                    window: 3,
                },
                Running {
                    label: "Notes".into(),
                    pid: 804,
                    born: 104,
                    image: "/System/Applications/Notes.app".into(),
                    #[cfg(windows)]
                    window: 4,
                },
                Running {
                    label: "Slack".into(),
                    pid: 805,
                    born: 105,
                    image: "/Applications/Slack.app".into(),
                    #[cfg(windows)]
                    window: 5,
                },
            ];
            match request {
                AppRequest::Open(ref wanted) => {
                    let target = apps
                        .iter()
                        .find(|a| a.matches(wanted))
                        .cloned()
                        .ok_or("I couldn't find that installed app. Try another name.")?;
                    Ok(Outcome::Opened(target.label.clone(), Some(target)))
                }
                AppRequest::PrepareClose { ref wanted, .. } => {
                    let target = apps
                        .iter()
                        .find(|a| a.matches(wanted))
                        .cloned()
                        .ok_or("not running")?;
                    Ok(Outcome::ReviewClose(target))
                }
                AppRequest::Close(target) => Ok(Outcome::Closed(target.label)),
                _ => Err("unexpected".into()),
            }
        }
        let dir = crate::store::fixture();
        let mut h = Harness::open(
            &dir,
            dir.join("absent"),
            None,
            Desktop::new(Detached, false).with_launcher(multi),
        )?;

        // Natural close verbs, split phrasal verbs, and trailing fillers.
        for (phrase, expected) in [
            ("Kill TextEdit.", "TextEdit"),
            ("Shut Calculator down.", "Calculator"),
            ("Please quit Notes right now.", "Notes"),
            ("Hey can you close Safari for me?", "Safari"),
            ("Close out of Slack.", "Slack"),
            ("Close the Safari window.", "Safari"),
            ("Would you mind closing Notes?", "Notes"),
        ] {
            let review = hear(&mut h, phrase);
            assert_eq!(review.card, Card::Approval, "{phrase} -> {review:?}");
            assert!(
                review.text.contains(expected),
                "{phrase} expected {expected} in {review:?}"
            );
            h.hear("cancel");
        }

        // Natural open verbs.
        for (phrase, expected) in [
            ("Pull up Calculator.", "Calculator is in front."),
            ("Fire up Notes right now.", "Notes is in front."),
            ("Switch over to Safari for me.", "Safari is in front."),
        ] {
            let reply = hear(&mut h, phrase);
            assert_eq!(reply.spoken, expected, "{phrase} -> {reply:?}");
        }

        // Multi-step non-app actions must return Ok(None) instead of hard-erroring.
        for multistep in [
            "open notes and write a grocery list",
            "launch calculator and calculate 25 times 4",
            "open discord and send a message",
        ] {
            assert!(
                h.application_command(multistep)?.is_none(),
                "expected Ok(None) for {multistep}"
            );
            assert!(
                h.app_scope(multistep)?.is_none(),
                "expected app_scope Ok(None) for {multistep}"
            );
        }

        // Compound open + close sequence executes both steps cleanly.
        let r = hear(&mut h, "Open Notes and close Calculator.");
        assert_eq!(r.card, Card::Approval, "{r:?}");
        assert!(r.text.contains("Calculator"), "{r:?}");
        let words = h.pending.as_ref().unwrap().words.clone();
        let done = hear(&mut h, &words);
        assert!(
            done.text.contains("Notes") && done.text.contains("Closed Calculator"),
            "{done:?}"
        );

        // Compound close + open sequence executes close, then opens second app after approval.
        let r2 = hear(&mut h, "Close Calculator and open Notes.");
        assert_eq!(r2.card, Card::Approval, "{r2:?}");
        assert!(r2.text.contains("Calculator"), "{r2:?}");
        let words2 = h.pending.as_ref().unwrap().words.clone();
        let done2 = hear(&mut h, &words2);
        assert!(
            done2.text.contains("Closed Calculator") && done2.text.contains("Notes"),
            "{done2:?}"
        );

        // Implied repeated close verb ("Close Safari and Slack").
        let r3 = hear(&mut h, "Close Safari and Slack.");
        assert_eq!(r3.card, Card::Approval, "{r3:?}");
        assert!(r3.text.contains("Safari"), "{r3:?}");
        let w3 = h.pending.as_ref().unwrap().words.clone();
        let r4 = hear(&mut h, &w3);
        assert_eq!(r4.card, Card::Approval, "{r4:?}");
        assert!(r4.text.contains("Slack"), "{r4:?}");
        let w4 = h.pending.as_ref().unwrap().words.clone();
        let done3 = hear(&mut h, &w4);
        assert!(
            done3.text.contains("Closed Safari") && done3.text.contains("Closed Slack"),
            "{done3:?}"
        );

        // Exclusions and negations must never route to app close.
        for safe_phrase in [
            "dont close safari",
            "never quit notes",
            "close my project",
            "close current tab",
            "close this window",
            "shut down my computer",
            "shut down my mac",
            "turn off approval words",
        ] {
            assert!(
                h.app_scope(safe_phrase)?.is_none(),
                "must not close an app for {safe_phrase}"
            );
        }

        drop(h);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn has_recent_app_close_for_task_not_running_and_ambiguous_close() -> Result<()> {
        fn backend(request: AppRequest, _: &AtomicBool) -> Result<Outcome> {
            let safari = Running {
                label: "Safari".into(),
                pid: 910,
                born: 401,
                image: "/System/Cryptexes/App/System/Applications/Safari.app".into(),
                #[cfg(windows)]
                window: 10,
            };
            let discord = Running {
                label: "Discord".into(),
                pid: 911,
                born: 402,
                image: "/Applications/Discord.app".into(),
                #[cfg(windows)]
                window: 11,
            };
            let discord_beta = Running {
                label: "Discord Beta".into(),
                pid: 912,
                born: 403,
                image: "/Applications/Discord Beta.app".into(),
                #[cfg(windows)]
                window: 12,
            };
            Ok(match request {
                AppRequest::Open(ref name) if safari.matches(name) => {
                    Outcome::Opened(safari.label.clone(), Some(safari))
                }
                AppRequest::PrepareClose { ref wanted, .. } if wanted == "disco" => {
                    Outcome::CloseChoices(vec![discord, discord_beta])
                }
                AppRequest::PrepareClose { ref wanted, .. } if wanted == "photoshop" => {
                    Outcome::NotRunning(wanted.clone())
                }
                AppRequest::CloseNamed { ref wanted, .. } if safari.matches(wanted) => {
                    Outcome::Closed(safari.label)
                }
                _ => Outcome::NotRunning("unknown".into()),
            })
        }
        let dir = crate::store::fixture();
        let mut h = Harness::open(
            &dir,
            dir.join("absent"),
            None,
            Desktop::new(Detached, false).with_launcher(backend),
        )?;

        assert!(!h.has_recent_app());
        let opened = hear(&mut h, "Open Safari.");
        assert_eq!(opened.spoken, "Safari is in front.", "{opened:?}");
        assert!(h.has_recent_app());

        // NotRunning and CloseChoices return clean Card::Desktop messages.
        let missing = hear(&mut h, "Close Photoshop.");
        assert_eq!(missing.card, Card::Desktop, "{missing:?}");
        assert!(missing.text.contains("Photoshop isn't running"), "{missing:?}");
        assert!(!h.has_recent_app());

        let ambig = hear(&mut h, "Close Disco.");
        assert_eq!(ambig.card, Card::Desktop, "{ambig:?}");
        assert!(
            ambig.text.contains("Discord") && ambig.text.contains("Discord Beta"),
            "{ambig:?}"
        );

        // close_for_task executes CloseNamed and settles desktop_task via verify_computer.
        let mut job = Job::new(1, Role::Agent, "close Safari");
        job.run = 1;
        job.status = Status::Applying;
        h.data().jobs.push(job);
        let _ = h.close_for_task("Safari".into())?;
        h.desktop_task = Some(computer::Flight {
            key: (1, 1),
            receipt: None,
        });
        let start = Instant::now();
        let mut settled = None;
        while h.busy() {
            if let Some(reply) = h.poll() {
                settled = Some(reply);
            }
            assert!(start.elapsed() < Duration::from_secs(4));
            std::thread::yield_now();
        }
        let reply = settled.expect("close reply");
        assert!(reply.text.starts_with("Closed Safari"), "{reply:?}");
        assert_eq!(h.profile().jobs[0].status, Status::Finished);
        assert!(
            h.profile().jobs[0].result.starts_with("Closed Safari"),
            "{:?}",
            h.profile().jobs[0]
        );
        assert_eq!(close_request("kill TextEdit").as_deref(), Some("textedit"));
        assert_eq!(close_request("close it"), None);

        drop(h);
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
