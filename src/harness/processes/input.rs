//! A reviewed, one-use pipe write. Select the BurnOS job, never a PID,
//! shell window or arbitrary process. The input itself is not a task goal.
use super::*;
const MISSING: &str =
    "That program has no open input. Say start interactive program, then the program name.";
const EXPIRED: &str = "That program or its input changed. I didn't send anything.";

#[derive(Clone, Debug)]
pub(in crate::harness) struct Entry {
    id: u64,
    run: u64,
    terminal: u64,
    data: Option<Vec<u8>>,
    frame: Option<tools::ConsoleFrame>,
}

enum Input<'a> {
    Text(&'a str, bool),
    Key(&'a str),
    Close,
}

// These are key encodings, not escape sequences supplied by the model.
fn named_key(name: &str, application: bool) -> Option<Vec<u8>> {
    let key = normal(name);
    let key = key
        .trim_start_matches("the ")
        .trim_end_matches(" key")
        .trim_start_matches("arrow ")
        .trim_end_matches(" arrow");
    let arrow = |code: u8| vec![0x1b, if application { b'O' } else { b'[' }, code];
    Some(match key {
        "up" => arrow(b'A'),
        "down" => arrow(b'B'),
        "right" => arrow(b'C'),
        "left" => arrow(b'D'),
        "home" => arrow(b'H'),
        "end" => arrow(b'F'),
        "return" | "enter" => vec![b'\r'],
        "space" | "space bar" | "spacebar" => vec![b' '],
        "tab" => vec![b'\t'],
        "shift tab" | "shift-tab" => b"\x1b[Z".to_vec(),
        "escape" | "esc" => vec![0x1b],
        "backspace" => vec![0x7f],
        "delete" => b"\x1b[3~".to_vec(),
        "page up" => b"\x1b[5~".to_vec(),
        "page down" => b"\x1b[6~".to_vec(),
        _ => return None,
    })
}

impl Harness {
    pub(in crate::harness) fn console_goal(
        &mut self,
        p: &crate::intent::Prediction,
        line: &str,
        raw: &str,
    ) -> Result<Option<Reply>> {
        use crate::intent::Intent as I;
        if !line.contains("terminal")
            && !line.contains("console")
            && !line.contains("pty")
            && capabilities::parse_deep_key_chord(line).is_some()
        {
            return Ok(None);
        }
        let addressed = line.split_whitespace().any(|s| {
            matches!(
                s,
                "terminal"
                    | "program"
                    | "prompt"
                    | "menu"
                    | "console"
                    | "command"
                    | "process"
                    | "input"
                    | "stdin"
                    | "executable"
                    | "shell"
                    | "interactively"
                    | "interactive"
                    | "pty"
            )
        });
        let explicit = p.target.as_deref();
        if matches!(p.intent, I::RunProgram | I::RunConsole) {
            if !addressed || line.contains(" and then ") {
                return Ok(None);
            }
            let mode = if p.intent == I::RunConsole {
                tools::TerminalMode::Console
            } else {
                tools::TerminalMode::Closed
            };
            let Some(args) = explicit else {
                let question = if mode == tools::TerminalMode::Console {
                    "Which program should I run with interactive input?"
                } else {
                    "Which program should I run?"
                };
                return Ok(Some(self.ask_tool(
                    question,
                    vec![],
                    decision::Missing::Executable {
                        mode,
                        cwd: self.cwd(),
                        terminal: self.profile().current,
                    },
                )));
            };
            // The entity must be an unchanged piece of the speaker's turn.
            // Only the user launch path can select an installed binary.
            if !raw.contains(args) || args.len() > 512 {
                return Ok(None);
            }

            return self.review_installed_program(args, mode).map(Some);
        }
        // Spoken text must address the program. A navigation key can
        // also refer to the currently active interactive prompt.
        if !addressed
            && (p.intent != I::ConsoleKey
                || p.value
                    .as_deref()
                    .and_then(|s| named_key(s, false))
                    .is_none())
        {
            return Ok(None);
        }
        if explicit.is_some() && !line.contains("terminal") && !line.contains("console") {
            return Ok(None);
        }
        let current = self.profile().current;
        let target = explicit
            .map(|s| number(&normal(s)).ok_or("Which terminal number?"))
            .transpose()?;
        let Some(terminal) = target.or(current) else {
            return if addressed {
                Err("There isn't an open terminal.".into())
            } else {
                Ok(None)
            };
        };
        let job = self.active_terminal_job(terminal)?;
        if !addressed && !job.is_some_and(|j| self.monitors[&j.id].accepts_input()) {
            return Ok(None);
        }
        if p.intent == I::ConsoleAsk {
            let text = if let Some(task) = job {
                let monitor = &self.monitors[&task.id];
                if monitor.frame().is_some_and(|f| f.protected) {
                    return Err("This program's output is hidden.".into());
                }
                monitor.current()
            } else {
                self.profile()
                    .terminals
                    .get(&terminal)
                    .ok_or("That terminal isn't open.")?
                    .last
                    .clone()
            };
            if text.trim().is_empty() {
                return Ok(Some(Reply::new(
                    Card::Terminal,
                    "There is no output to explain yet.",
                )));
            }
            if text.contains("[sensitive output hidden]")
                || text.contains("[console display limit reached]")
                || crate::web::flagged(&text)
                || sensitive(&text)
                || self.providers.contains_key(&text)
            {
                return Err("This terminal may contain private data or instructions to an assistant. I kept it out of the model.".into());
            }
            if raw.len() > 512 {
                return Err("Ask a shorter question about this terminal.".into());
            }
            let source = interruption::Source::Terminal(format!("terminal {terminal}"));
            let excerpt = last_lines(&text, 24)
                .into_iter()
                .map(|s| {
                    if let Some(item) = s.strip_prefix("▸ ") {
                        format!("[highlighted] {item}")
                    } else if let Some(item) = s.strip_prefix("› ") {
                        format!("[cursor] {item}")
                    } else {
                        s
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            return self.isolated_answer(raw, Some((source, excerpt))).map(Some);
        }
        let payload = || {
            p.value
                .as_deref()
                .filter(|s| !s.is_empty() && raw.contains(s))
                .ok_or("I couldn't tell what you wanted to send. Nothing was sent.")
        };
        let value = match p.intent {
            I::ConsoleClose => Input::Close,
            I::ConsoleKey => Input::Key(payload()?),
            I::ConsoleType | I::ConsoleSend => Input::Text(payload()?, p.intent == I::ConsoleSend),
            _ => return Ok(None),
        };
        self.review_terminal_input(terminal, value)
    }
}

impl Harness {
    pub(in crate::harness) fn input_command(
        &mut self,
        line: &str,
        raw: &str,
    ) -> Result<Option<Reply>> {
        let line = commands::lead(line);
        let (target, content, newline) = if matches!(
            line,
            "close input" | "close terminal input" | "finish input" | "send end of file"
        ) {
            (None, None, false)
        } else if let Some(n) = suffix(
            line,
            &[
                "close input to terminal ",
                "close input for terminal ",
                "close terminal input for ",
            ],
        ) {
            (Some(n), None, false)
        } else if matches!(
            line,
            "send return to terminal"
                | "press return in terminal"
                | "send a blank line to terminal"
        ) {
            (None, Some(""), true)
        } else if let Some(n) = suffix(
            line,
            &["press return in terminal ", "send return to terminal "],
        ) {
            (Some(n), Some(""), true)
        } else if let Some(s) = suffix(
            line,
            &[
                "send to terminal ",
                "submit to terminal ",
                "write to terminal ",
                "right to terminal ",
                "send a line to terminal ",
            ],
        ) {
            let (n, words) = s
                .trim_start_matches("number ")
                .split_once(' ')
                .ok_or("Say send to terminal one followed by the public text.")?;
            (
                Some(n),
                Some(words),
                !(line.starts_with("write ") || line.starts_with("right ")),
            )
        } else if let Some(s) = suffix(
            line,
            &[
                "send terminal input ",
                "submit terminal input ",
                "send a line to the terminal ",
                "send to the terminal ",
            ],
        ) {
            (None, Some(s), true)
        } else {
            return Ok(None);
        };
        let terminal = match target {
            Some(n) => number(n).ok_or("Say the terminal number.")?,
            None => self.profile().current.ok_or(MISSING)?,
        };
        let owned = content.map(|words| {
            if words.is_empty() {
                String::new()
            } else {
                recall::spoken_tail(raw, words)
            }
        });
        let input = owned
            .as_deref()
            .map_or(Input::Close, |v| Input::Text(v, newline));
        self.review_terminal_input(terminal, input)
    }
    fn review_terminal_input(&mut self, terminal: u64, input: Input<'_>) -> Result<Option<Reply>> {
        let job = self.active_terminal_job(terminal)?.ok_or(MISSING)?;
        if !self
            .monitors
            .get(&job.id)
            .is_some_and(|m| m.accepts_input())
        {
            return Err(MISSING.into());
        }
        let frame = self.monitors[&job.id].frame();
        let mut data = None;
        if frame.is_some_and(|f| f.protected) && !matches!(input, Input::Close) {
            return Err("The console is hidden. I can't send a reply to that prompt.".into());
        }
        let review = match input {
            Input::Key(name) => {
                let state = frame.ok_or("That program has no interactive console.")?;
                data = Some(
                    named_key(name, state.application_keys)
                        .ok_or("I couldn't identify a single navigation key.")?,
                );
                format!("Send the {} key", normal(name).trim_end_matches(" key"))
            }
            Input::Close if frame.is_some() => {
                "Send the end-of-file key and close BurnOS input".to_owned()
            }
            Input::Close => "Close standard input".to_owned(),
            Input::Text("", true) => {
                data = Some(vec![b'\n']);
                "Send a blank line".to_owned()
            }
            Input::Text(text, newline) => {
                if text.len() > 512
                    || text.trim().is_empty()
                    || !tools::ordinary_terminal_text(text)
                    || self.providers.contains_key(text)
                {
                    return Err("Use one short line of public text. Keep credentials out of terminal input.".into());
                }
                let mut bytes = text.as_bytes().to_vec();
                if newline {
                    bytes.push(b'\n');
                }
                data = Some(bytes);
                let ending = if newline {
                    "and press Return"
                } else {
                    "without Return"
                };
                format!("Send “{text}” {ending}")
            }
        };
        let entry = Entry {
            id: job.id,
            run: job.run,
            terminal,
            data,
            frame,
        };
        let note = format!(
            "{review} to task {} in terminal {terminal}, running {}? The program may act on it immediately.",
            job.id, job.goal
        );
        Ok(Some(self.review(Action::Input(entry), note)))
    }
    pub(in crate::harness) fn send_input(&mut self, entry: Entry) -> Result<Reply> {
        self.projects.check()?;
        let Entry {
            id,
            run,
            terminal,
            data,
            frame,
        } = entry;
        let job = self.active_terminal_job(terminal)?.ok_or(EXPIRED)?;
        if job.id != id || job.run != run || job.role != Role::Terminal {
            return Err(EXPIRED.into());
        }
        let m = self.monitors.get(&id).ok_or(EXPIRED)?;
        let tx = self.tx.clone();
        let closed = data.is_none();
        m.submit_input(data, frame, move |ok| {
            let _ = tx.send(Event::Input {
                id,
                run,
                closed,
                ok,
            });
        })?;
        Ok(Reply::silent(
            Card::Terminal,
            format!("Checking terminal {terminal}…"),
        ))
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use crate::desktop::{Desktop, Detached};

    fn approve(h: &mut Harness) -> Reply {
        let words = h.pending.as_ref().unwrap().words.clone();
        assert!(!words.is_empty());
        h.hear(&words)
    }
    fn until(h: &mut Harness, f: impl Fn(&Harness) -> bool) {
        let start = Instant::now();
        while !f(h) {
            if let Some(reply) = h.poll() {
                assert_ne!(reply.card, Card::Error, "{reply:?}");
            }
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "{:?}",
                h.profile().jobs
            );
            std::thread::sleep(Duration::from_millis(3));
        }
    }
    #[test]
    fn voice_submits_only_to_reviewed_live_job() -> Result<()> {
        let root = crate::store::fixture();
        let mut h = Harness::open(
            &root,
            root.join("absent"),
            None,
            Desktop::new(Detached, true),
        )?;
        h.model = brain::Dispatcher::dormant();
        let r = h.hear("Start interactive program cat.");
        assert_eq!(r.card, Card::Approval, "{r:?}");
        assert!(r.text.contains("/bin/cat") && r.text.contains("input open"));
        assert_eq!(approve(&mut h).card, Card::Terminal);
        until(&mut h, |h| {
            h.monitors.get(&1).is_some_and(|m| m.accepts_input())
        });
        let r = h.hear("Send to terminal one Wrong text");
        assert_eq!(r.card, Card::Approval, "{r:?}");
        h.hear("cancel");
        assert!(!h.has_pending());
        assert!(h.monitors[&1].current().is_empty());
        let r = h.hear("Write to terminal one Blue");
        assert_eq!(r.card, Card::Approval, "{r:?}");
        let Action::Input(saved) = h.pending.as_ref().unwrap().action.clone() else {
            panic!()
        };
        let mut wrong = saved.clone();
        wrong.run += 1;
        assert!(h.send_input(wrong).is_err());
        assert_eq!(approve(&mut h).card, Card::Terminal);
        until(&mut h, |h| h.profile().jobs[0].progress == "Input sent.");
        assert_eq!(h.hear("Send to terminal one Sky").card, Card::Approval);
        approve(&mut h);
        until(&mut h, |h| h.monitors[&1].current() == "BlueSky");
        assert!(h.hear("Read the last lines").text.contains("BlueSky"));
        assert_eq!(h.hear("Close input").card, Card::Approval);
        approve(&mut h);
        until(&mut h, |h| !h.busy());
        let result = &h.profile().jobs[0];
        assert_eq!(result.status, Status::Finished);
        assert!(result.result.contains("BlueSky") && !result.result.contains("Wrong text"));
        assert!(h.send_input(saved).is_err());
        assert_eq!(h.profile().jobs.len(), 1);
        drop(h);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
