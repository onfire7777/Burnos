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
        let job = self.active_terminal_job(terminal)?.ok_or(MISSING)?;
        if !self
            .monitors
            .get(&job.id)
            .is_some_and(|m| m.accepts_input())
        {
            return Err(MISSING.into());
        }
        let mut data = None;
        let review = match content {
            None => "Close standard input".to_owned(),
            Some("") => {
                data = Some(vec![b'\n']);
                "Send a blank line".to_owned()
            }
            Some(words) => {
                let text = recall::spoken_tail(raw, words);
                if text.len() > 512
                    || text.trim().is_empty()
                    || !tools::ordinary_terminal_text(&text)
                    || self.providers.contains_key(&text)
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
        } = entry;
        let job = self.active_terminal_job(terminal)?.ok_or(EXPIRED)?;
        if job.id != id || job.run != run || job.role != Role::Terminal {
            return Err(EXPIRED.into());
        }
        let m = self.monitors.get(&id).ok_or(EXPIRED)?;
        let tx = self.tx.clone();
        let closed = data.is_none();
        m.submit_input(data, move |ok| {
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
