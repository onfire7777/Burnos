//! Direct foreground requests only. A model never receives the installed
//! app list or a way to call the native launcher.
use super::*;
use crate::platform::applications::{App, Outcome, Request as AppRequest, Running};

const LIMIT: usize = 4;
const CHANGED: &str = "Please ask for an app by name.";

#[derive(Default)]
pub(super) struct Menu {
    names: std::collections::BTreeSet<String>,
    scan: Option<Receiver<std::collections::BTreeSet<String>>>,
    asking: Option<(Instant, u64)>,
    focus: Option<(Instant, u64, Running)>,
    pending: Option<PendingApp>,
    page: Option<Page>,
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

pub(super) fn valid_name(name: &str) -> Result<()> {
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

pub(super) fn open_request(line: &str) -> Option<&str> {
    let line = commands::polite(line);
    if line.starts_with("open source ") || line.starts_with("open ended ") {
        return None;
    }
    let name = suffix(
        line,
        &[
            "open up ",
            "open ",
            "launch ",
            "switch to ",
            "bring up ",
            "start the app ",
            "start app ",
        ],
    )
    .or_else(|| line.strip_prefix("bring ")?.strip_suffix(" to the front"))?;
    let name = name.strip_suffix(" for me").unwrap_or(name);
    let name = name.strip_prefix("the ").unwrap_or(name);
    let name = name
        .strip_prefix("application ")
        .or_else(|| name.strip_prefix("app "))
        .unwrap_or(name);
    if name == "settings app" {
        return Some("system settings");
    }
    Some(name.strip_suffix(" app").unwrap_or(name))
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
                        let sound = crate::platform::applications::phonetic(&compact);
                        names.insert(norm);
                        names.insert(compact);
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

    fn remember_app(&mut self, front: Running) {
        if front.born != 0 && !front.image.is_empty() {
            self.applications.focus = Some((Instant::now(), self.memory.turn, front));
        }
    }

    pub(super) fn app_scope(&mut self, line: &str) -> Result<Option<Reply>> {
        let plain = commands::polite(line);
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
            let aliased = crate::platform::applications::canonical_alias(&compact);
            let sound = crate::platform::applications::phonetic(&compact);
            self.applications.names.contains(name)
                || self.applications.names.contains(&compact)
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
        if let Some(app) = open_request(plain)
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
        let Some(query) = suffix(plain, &["close ", "quit ", "exit ", "shut down "]) else {
            return Ok(None);
        };
        let query = query.strip_suffix(" for me").unwrap_or(query);
        let query = query.strip_prefix("the ").unwrap_or(query);
        if matches!(
            query,
            "terminal"
                | "reader"
                | "web reader"
                | "live page"
                | "live browser"
                | "this page"
                | "page"
                | "project"
                | "input"
                | "terminal input"
                | "browser tab"
                | "tab"
                | "window"
                | "microphone"
                | "settings"
                | "burnos"
                | "burn os"
        ) || query.starts_with("terminal ")
            // This runs before inference. Leave stdin requests with the
            // terminal expert even when a speaker says "close the input".
            || ["input", "standard input", "stdin", "console input"]
                .iter().any(|prefix| commands::name_prefix(query, prefix).is_some())
        {
            return Ok(None);
        }
        let query = query
            .strip_prefix("app ")
            .or_else(|| query.strip_prefix("application "))
            .unwrap_or(query);
        let query = query.strip_suffix(" app").unwrap_or(query);
        let (wanted, reference) =
            if matches!(query, "it" | "this" | "that" | "that one" | "this one") {
                let Some((_, _, prior)) =
                    self.applications.focus.take().filter(|(start, turn, ..)| {
                        start.elapsed() < Duration::from_secs(90) && *turn + 1 == self.memory.turn
                    })
                else {
                    return Ok(Some(Reply::new(
                        Card::Desktop,
                        "Which app do you want me to close?",
                    )));
                };
                (prior.label.clone(), Some(prior))
            } else {
                valid_name(query)?;
                (query.to_owned(), None)
            };
        self.launch(AppRequest::PrepareClose { wanted, reference })
            .map(Some)
    }

    pub(super) fn application_command(&mut self, line: &str) -> Result<Option<Reply>> {
        let plain = commands::polite(line);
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
        let message = match &request {
            AppRequest::Visit(_) => "Opening in your browser…",
            AppRequest::Foreground => "Checking the active app…",
            AppRequest::PrepareClose { .. } | AppRequest::Close(_) => {
                "Checking the app before closing…"
            }
            _ => "Checking installed apps…",
        };
        self.stop_chat()?;
        self.desktop.clear();
        self.applications.clear();
        let launcher = self
            .desktop
            .launcher
            .filter(|_| !self.desktop.preview_only)
            .ok_or("Preview only. Nothing opened.")?;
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
        self.applications.clear();
        match result? {
            Outcome::Front(front) => {
                let message = format!("{} is in front.", front.label);
                self.remember_app(front);
                Ok(Some(Reply::new(Card::Desktop, message)))
            }
            Outcome::ReviewClose(front) => {
                let message = front.review();
                Ok(Some(self.review(Action::CloseApp(front), message)))
            }
            Outcome::Closed(name) => {
                let suffix = if cfg!(windows) { " window" } else { "" };
                Ok(Some(Reply::new(
                    Card::Desktop,
                    format!("Closed {name}{suffix}."),
                )))
            }
            Outcome::Unconfirmed(label, pid) => {
                if let (Some(pid), Some(check)) = (pid, inspect) {
                    return Ok(Some(self.inspect_later(pid, check, true)));
                }
                // No receipt. poll_computer records uncertainty for a delegated launch.
                Ok(Some(Reply::new(
                    Card::Desktop,
                    format!(
                        "I asked the desktop to open {label}, but I couldn't confirm it was in front."
                    ),
                )))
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
                Ok(Some(Reply::new(Card::Desktop, result)))
            }
            Outcome::Choices(items) => {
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
            "Open Discord and send a message",
            "Open ../Discord",
            "Launch https://example.com",
            "Open Discord --test",
            "Open missing",
        ] {
            assert_eq!(hear(&mut h, unsupported).card, Card::Error);
        }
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
}
