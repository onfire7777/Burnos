//! A task borrows the same desktop controller as speech. A native capture is
//! a local, numbered control list. Window names, labels and field contents
//! do not enter the job receipt or return to a hosted model.
use super::*;
use crate::{
    brain::{
        Tool,
        computer::{Computer, Direction},
    },
    desktop::Command,
    platform::applications::Request as AppRequest,
};
use controls::Inspect;

#[derive(Debug)]
pub(super) struct Flight {
    pub key: (u64, u64),
    pub receipt: Option<String>,
}

fn launch_goal(goal: &str) -> Option<(String, Option<Inspect>)> {
    let line = normal(goal);
    let (command, inspect) = controls::split(commands::polite(&line));
    if crate::desktop::Shortcut::parse(command).is_some() {
        return None;
    }
    let app = applications::open_request(command)?;
    if app.is_empty()
        || app.contains('.')
        || app.contains(" dot ")
        || app.contains("://")
        || [
            "website ",
            "file ",
            "folder ",
            "project ",
            "terminal in ",
            "page ",
            "link ",
        ]
        .iter()
        .any(|p| app.starts_with(p))
        || number(app.trim_start_matches("number ")).is_some()
        || applications::valid_name(app).is_err()
    {
        return None;
    }
    Some((app.to_owned(), inspect))
}

fn close_goal(goal: &str) -> Option<String> {
    let line = normal(goal);
    let plain = commands::polite(&line);
    if crate::desktop::Shortcut::parse(plain).is_some() {
        return None;
    }
    let query = suffix(
        plain,
        &[
            "close out of ",
            "quit out of ",
            "exit out of ",
            "force quit ",
            "force close ",
            "shut down ",
            "close down ",
            "terminate ",
            "close ",
            "quit ",
            "exit ",
            "kill ",
        ],
    )
    .or_else(|| {
        plain
            .strip_prefix("shut ")
            .and_then(|s| s.strip_suffix(" down"))
    })
    .or_else(|| {
        plain
            .strip_prefix("close ")
            .and_then(|s| s.strip_suffix(" down"))
    })?;
    let query = query.strip_prefix("the ").unwrap_or(query);
    let query = query
        .strip_prefix("application ")
        .or_else(|| query.strip_prefix("app "))
        .unwrap_or(query);
    let query = query
        .strip_suffix(" app")
        .or_else(|| query.strip_suffix(" application"))
        .or_else(|| query.strip_suffix(" window"))
        .unwrap_or(query);
    if query.is_empty()
        || matches!(
            query,
            "terminal"
                | "reader"
                | "web reader"
                | "live page"
                | "live browser"
                | "this page"
                | "page"
                | "project"
                | "my project"
                | "input"
                | "terminal input"
                | "stdin"
                | "standard input"
                | "browser tab"
                | "tab"
                | "current tab"
                | "window"
                | "microphone"
                | "settings"
                | "burnos"
                | "burn os"
                | "it"
                | "this"
                | "that"
        )
        || query.starts_with("terminal ")
        || query.contains('.')
        || query.contains("://")
        || applications::valid_name(query).is_err()
    {
        return None;
    }
    Some(query.to_owned())
}

pub(super) fn direct_agent(goal: &str) -> Option<Tool> {
    if !brain::needs_tools(&Role::Agent, goal) {
        return None;
    }
    let line = normal(goal);
    let plain = commands::polite(&line);
    let tool = if let Some((app, check)) = launch_goal(goal) {
        Computer::FocusApp {
            app,
            capture_after: check.is_some(),
        }
    } else if let Some(app) = close_goal(goal) {
        Computer::CloseApp { app }
    } else if matches!(
        plain,
        "show controls"
            | "list controls"
            | "show buttons"
            | "show numbered controls"
            | "read the screen"
            | "what can i click"
    ) {
        Computer::Capture {
            mode: Default::default(),
        }
    } else {
        let (op, after) = controls::split(plain);
        if after.as_ref().is_some_and(|i| !matches!(i, Inspect::List)) {
            return None;
        }
        let capture_after = after.is_some();
        if let Some(n) = suffix(
            op,
            &["click control ", "click number ", "click on control "],
        ) {
            let element = usize::try_from(number(n.trim_start_matches("number "))?).ok()?;
            Computer::Click {
                element,
                capture_after,
            }
        } else {
            let parsed = Command::parse(op, goal)
                .or_else(|| capabilities::parse_deep_key_chord(op))?;
            match parsed {
                Command::Press(keys) => Computer::Key {
                    keys,
                    capture_after,
                },
                Command::Type(text) => Computer::Type {
                    text,
                    capture_after,
                },
                Command::Scroll(by) => Computer::Scroll {
                    direction: if by > 0 {
                        Direction::Up
                    } else {
                        Direction::Down
                    },
                    capture_after,
                },
                Command::FocusField(_)
                | Command::Click(_)
                | Command::Zoom(_)
                | Command::SwitchTab(_)
                | Command::Shortcut(_)
                | Command::KeyChord(_) => {
                    return Some(Tool::Desktop {
                        action: plain.to_string(),
                    });
                }
                _ => return None,
            }
        }
    };
    Some(Tool::ComputerUse(tool))
}

fn proposal(p: crate::desktop::Proposal, after: Option<Inspect>) -> (Action, String) {
    let mut review = p.summary();
    if let Some(check) = &after {
        review += &check.hint();
    }
    (Action::Desktop(p, after), review)
}

impl Harness {
    pub(super) fn propose_native_command(&mut self, action: &str) -> Result<(Action, String)> {
        let line = normal(action);
        let (plain, after) = controls::split(&line);
        let command = Command::parse(plain, action)
            .or_else(|| capabilities::parse_deep_key_chord(plain))
            .ok_or("Unsupported desktop action.")?;
        if let Command::Type(text) = &command {
            self.check_agent_text(text)?;
        }
        Ok(proposal(self.desktop.propose(command)?, after))
    }
    pub(super) fn check_agent_text(&self, text: &str) -> Result<()> {
        if text.trim().is_empty()
            || text.len() > 1024
            || text.chars().any(char::is_control)
            || sensitive(text)
            || self.providers.contains_key(text)
        {
            return Err("Use short text without credentials or control characters.".into());
        }
        Ok(())
    }

    pub(super) fn propose_computer(&mut self, id: u64, tool: Computer) -> Result<(Action, String)> {
        let goal = &self.select(Some(id), false)?.goal;
        if !brain::needs_tools(&Role::Agent, goal) {
            return Err("This request is for an answer only.".into());
        }
        let (command, capture) = match tool {
            Computer::FocusApp { app, capture_after } => {
                let (name, check) = if let Some((name, check)) =
                    launch_goal(goal).filter(|(name, _)| *name == normal(&app))
                {
                    (name, check)
                } else {
                    if app.chars().any(char::is_control)
                        || app.contains('.')
                        || app.contains("://")
                    {
                        return Err("Name one installed app to open in your task.".into());
                    }
                    let name = normal(&app);
                    applications::valid_name(&name)?;
                    (name, None)
                };
                let check = check.or(capture_after.then_some(Inspect::List));
                let summary = format!(
                    "Open {name}?{}",
                    check.as_ref().map_or(String::new(), Inspect::hint)
                );
                return Ok((Action::FocusApp(name, check), summary));
            }
            Computer::CloseApp { app } => {
                if app.chars().any(char::is_control) {
                    return Err("Name one running app to close.".into());
                }
                let display = app.split_whitespace().collect::<Vec<_>>().join(" ");
                let name = normal(&display);
                applications::valid_name(&name)?;
                if self.desktop.preview_only {
                    return Err("Preview only. Nothing closed.".into());
                }
                if self.desktop.launcher.is_none() {
                    return Err("No desktop launcher is attached.".into());
                }
                let summary = format!("Close {display}?");
                return Ok((Action::CloseAppNamed(name), summary));
            }
            Computer::Capture { .. } => {
                #[cfg(windows)]
                {
                    return self.propose_windows_capture();
                }
                #[cfg(not(windows))]
                {
                    let target = self.desktop.available()?;
                    let msg = format!(
                        "Show the accessible controls in “{}” locally?",
                        clip(&target.window, 96)
                    );
                    return Ok((Action::Capture(target), msg));
                }
            }
            Computer::Click {
                element,
                capture_after,
            } => {
                if element == 0 {
                    return Err("Choose a control number from the current list.".into());
                }
                #[cfg(windows)]
                {
                    let _ = capture_after;
                    return self.propose_windows_click(element);
                }
                #[cfg(not(windows))]
                return Ok(proposal(
                    self.desktop.choose(&element.to_string())?,
                    capture_after.then_some(Inspect::List),
                ));
            }
            Computer::Scroll {
                direction,
                capture_after,
            } => (
                Command::Scroll(if direction == Direction::Up { 5 } else { -5 }),
                capture_after,
            ),
            Computer::Key {
                keys,
                capture_after,
            } => {
                let norm_keys = normal(&keys);
                let name = format!("press {norm_keys}");
                let cmd = Command::parse(&name, &name)
                    .or_else(|| capabilities::parse_deep_key_chord(&name))
                    .or_else(|| capabilities::parse_deep_key_chord(&norm_keys));
                let Some(
                    cmd @ (Command::Press(_)
                    | Command::Shortcut(_)
                    | Command::SwitchTab(_)
                    | Command::Zoom(_)
                    | Command::KeyChord(_)),
                ) = cmd
                else {
                    return Err("Unsupported key for this window.".into());
                };
                (cmd, capture_after)
            }
            Computer::Type {
                text,
                capture_after,
            } => {
                self.check_agent_text(&text)?;
                #[cfg(windows)]
                {
                    let _ = capture_after;
                    return self.propose_windows_type(text);
                }
                #[cfg(not(windows))]
                {
                    (Command::Type(text), capture_after)
                }
            }
        };
        Ok(proposal(
            self.desktop.propose(command)?,
            capture.then_some(Inspect::List),
        ))
    }
    pub(super) fn focus_for_task(&mut self, app: String, check: Option<Inspect>) -> Result<Reply> {
        applications::valid_name(&app)?;
        self.launch_with(AppRequest::Open(app), check)
    }
    pub(super) fn interrupt_computer(&mut self) -> bool {
        self.calculation = None;
        self.observation = None;
        self.applications.cancel();
        let Some(flight) = self.desktop_task.take() else {
            return false;
        };
        self.end_chain(
            flight.key,
            Status::Unconfirmed,
            "Interrupted while checking the desktop. Verify the app before trying again.".into(),
        );
        true
    }
    pub(super) fn verify_computer(&mut self, text: String) {
        if let Some(flight) = self.desktop_task.as_mut() {
            flight.receipt = Some(text);
        }
    }
    pub(super) fn poll_computer(&mut self) -> Result<Option<Reply>> {
        if !self.applications.busy() && self.observation.is_none() {
            return Ok(None);
        }
        if let Some(flight) = &self.desktop_task
            && !self
                .profile()
                .jobs
                .iter()
                .any(|j| (j.id, j.run) == flight.key && j.status == Status::Applying)
        {
            self.interrupt_computer();
            return Ok(None);
        }
        let next = if self.applications.busy() {
            self.poll_applications()
        } else {
            Ok(self.poll_observation())
        };
        if self.applications.busy() || self.observation.is_some() {
            return next;
        }
        let Some(flight) = self.desktop_task.take() else {
            return next;
        };
        let key = flight.key;
        if let Some(pending) = self.pending.as_mut()
            && pending.owner.is_none()
            && matches!(pending.action, Action::Desktop(..))
            && matches!(&next,Ok(Some(r)) if r.card==Card::Approval)
        {
            pending.owner = Some(key);
            let job = self
                .data()
                .jobs
                .iter_mut()
                .find(|j| (j.id, j.run) == key)
                .ok_or("Task expired.")?;
            job.status = Status::Review;
            job.progress = "Awaiting a separate desktop review".into();
            job.result = job.progress.clone();
            if let Err(e) = self.store.save() {
                self.pending = None;
                self.end_chain(
                    key,
                    Status::Paused,
                    "Stopped before the next desktop action.".into(),
                );
                return Err(e);
            }
        } else if let Some(receipt) = flight.receipt {
            self.settle(key, true, receipt)?;
        } else {
            let (status, text) = match &next {
                Ok(Some(Reply {
                    view: View::Apps(_),
                    ..
                })) => (
                    Status::Paused,
                    "Several installed apps matched. Choose a specific app.",
                ),
                Ok(Some(Reply {
                    view: View::Controls(_),
                    ..
                })) => (
                    Status::Paused,
                    "Several controls matched. Choose a specific target.",
                ),
                Ok(Some(r)) if r.text.contains("Say which one to close.") => (
                    Status::Paused,
                    "Several running apps matched. Choose a specific app.",
                ),
                Ok(Some(r)) if r.card == Card::Error => (Status::Failed, r.text.as_str()),
                Err(_) => (Status::Failed, "Desktop action failed."),
                _ => (
                    Status::Unconfirmed,
                    "I couldn't verify the requested desktop result. Check the window before trying again.",
                ),
            };
            self.end_chain(key, status, text.into());
            self.store.save()?;
        }
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::{Backend, Desktop, Detached, Proposal, Target};
    use crate::platform::applications::{Outcome, Running};

    struct SimpleBackend;
    impl Backend for SimpleBackend {
        fn focus(&mut self) -> Result<Target> {
            Ok(Target {
                pid: 42,
                window: "Editor".into(),
                focus: "Toolbar".into(),
                editable: true,
                secure: false,
            })
        }
        fn labels(&mut self, _: &Target) -> Result<Vec<String>> {
            Ok(vec!["Send".into(), "Cancel".into()])
        }
        fn dispatch(&mut self, _: &Proposal) -> Result<String> {
            Ok("Sent".into())
        }
    }

    #[test]
    fn direct_agent_recognizes_close_goals_and_preserves_exclusions() {
        for (goal, expected) in [
            ("Close Safari", "safari"),
            ("Kill Calculator", "calculator"),
            ("Shut Notes down", "notes"),
            ("Hey can you quit Slack for me right now?", "slack"),
            ("Close out of Chrome", "chrome"),
        ] {
            assert_eq!(
                direct_agent(goal),
                Some(Tool::ComputerUse(Computer::CloseApp {
                    app: expected.into(),
                })),
                "{goal}"
            );
        }
        for ignored in [
            "Close Safari without tools",
            "Close terminal",
            "Close stdin",
            "Close BurnOS",
            "Close it",
        ] {
            assert!(direct_agent(ignored).is_none(), "{ignored}");
        }
    }

    #[test]
    fn propose_computer_supports_compound_focus_natural_click_and_close_app() -> Result<()> {
        fn launcher(req: AppRequest, _: &AtomicBool) -> Result<Outcome> {
            let safari = Running {
                label: "Safari".into(),
                pid: 88,
                born: 123,
                image: "/Applications/Safari.app".into(),
                #[cfg(windows)]
                window: 1,
            };
            match req {
                AppRequest::PrepareClose { wanted, .. } if wanted == "safari" => {
                    Ok(Outcome::ReviewClose(safari))
                }
                _ => Err("unexpected".into()),
            }
        }
        let dir = crate::store::fixture();
        let mut h = Harness::open(
            &dir,
            dir.join("absent"),
            None,
            Desktop::new(SimpleBackend, false).with_launcher(launcher),
        )?;
        h.model = brain::Dispatcher::dormant();
        // Compound goal can now propose FocusApp via agent without launch_goal failure.
        h.data()
            .jobs
            .push(Job::new(1, Role::Agent, "Open Notes and write a grocery list"));
        let (action, summary) = h.propose_computer(
            1,
            Computer::FocusApp {
                app: "Notes".into(),
                capture_after: false,
            },
        )?;
        assert!(matches!(action, Action::FocusApp(ref name, None) if name == "notes"));
        assert!(summary.contains("Open notes?"), "{summary}");

        // Natural agent Click resolves against current controls without verbatim "click control 1".
        let _ = h.desktop.controls("")?;
        h.data()
            .jobs
            .push(Job::new(2, Role::Agent, "Click the send button"));
        let (action, summary) = h.propose_computer(
            2,
            Computer::Click {
                element: 1,
                capture_after: false,
            },
        )?;
        assert!(matches!(action, Action::Desktop(..)));
        assert!(summary.contains("Send"), "{summary}");

        // Computer::CloseApp proposes Action::CloseAppNamed so ApprovalMode governs once with zero double-approval.
        h.data().jobs.push(Job::new(3, Role::Agent, "Kill Safari"));
        let (action, summary) = h.propose_computer(
            3,
            Computer::CloseApp {
                app: "Safari".into(),
            },
        )?;
        assert!(matches!(action, Action::CloseAppNamed(ref name) if name == "safari"));
        assert!(summary.contains("Safari"), "{summary}");

        drop(h);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn propose_computer_close_respects_preview_only() -> Result<()> {
        let dir = crate::store::fixture();
        let mut h = Harness::open(
            &dir,
            dir.join("absent"),
            None,
            Desktop::new(Detached, true),
        )?;
        h.data().jobs.push(Job::new(1, Role::Agent, "Kill Safari"));
        let err = h
            .propose_computer(
                1,
                Computer::CloseApp {
                    app: "Safari".into(),
                },
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("Preview only"), "{err}");
        drop(h);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
