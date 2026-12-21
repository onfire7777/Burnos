//! Direct foreground requests only. A model never receives the installed
//! app list or a way to call the native launcher.
use super::*;
use crate::platform::applications::{App, Outcome, Request as AppRequest};

const LIMIT: usize = 4;
const CHANGED: &str = "Say show apps, then open app and its number.";

#[derive(Default)]
pub(super) struct Menu {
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
        *self = Self::default();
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
    Some(name.strip_suffix(" app").unwrap_or(name))
}

impl Harness {
    pub(super) fn application_command(&mut self, line: &str) -> Result<Option<Reply>> {
        let plain = commands::polite(line);
        let (plain, inspect) = controls::split(plain);
        let request = if matches!(
            plain,
            "show apps"
                | "show my apps"
                | "show installed apps"
                | "list apps"
                | "list applications"
                | "show applications"
                | "what apps can you open"
        ) {
            AppRequest::Find(String::new())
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
        let message = if matches!(&request, AppRequest::Visit(_)) {
            "Opening in your browser…"
        } else {
            "Checking installed apps…"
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
            Outcome::Opened(label, pid) => {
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
                self.verify_computer("The desktop accepted the app request.".into());
                Ok(Some(Reply::new(Card::Desktop, format!("Opening {label}."))))
            }
            Outcome::Choices(items) => {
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
            assert!(matches!(target, "Discord" | "Visual Studio Code"));
            Ok(Some(42))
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
        assert!(matches!(hear(&mut h, "Show apps").view, View::Apps(_)));
        assert!(
            hear(&mut h, "More apps")
                .text
                .contains("Visual Studio Code")
        );
        assert_eq!(hear(&mut h, "Open app one").card, Card::Error);
        assert_eq!(
            hear(&mut h, "Open app six").spoken,
            "Opening Visual Studio Code."
        );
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
}
