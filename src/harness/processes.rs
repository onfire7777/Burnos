//! Live local terminal state. Jobs own the durable outcome. Snapshots stay
//! in RAM, and no process output ever routes through the command parser.
use super::*;
mod follow;
mod input;
mod launch;
pub(super) use follow::diagnostic;
pub(super) use input::Entry;

/// Cancellation stays asynchronous while the orb is in use. On shutdown
/// the last worker must be allowed to drop its process group before the
/// main thread exits. Stopped commands still count until cleanup finishes.
pub(super) struct Workers {
    lifetime: Option<Arc<Sender<()>>>,
    closed: Receiver<()>,
}
impl Default for Workers {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            lifetime: Some(Arc::new(tx)),
            closed: rx,
        }
    }
}
impl Workers {
    pub(super) fn active(&self) -> bool {
        self.lifetime
            .as_ref()
            .is_some_and(|w| Arc::strong_count(w) > 1)
    }
    pub(super) fn spawn(&self, run: impl FnOnce() + Send + 'static) {
        let token = self.lifetime.clone();
        std::thread::spawn(move || {
            let _active = token;
            run();
        });
    }
}
impl Drop for Workers {
    fn drop(&mut self) {
        self.lifetime.take();
        // A stalled OS operation must not strand app shutdown forever.
        let _ = self.closed.recv_timeout(Duration::from_secs(2));
    }
}

pub(super) fn version_request(line: &str) -> Option<&'static str> {
    let request = commands::polite(line);
    let tool = request
        .strip_prefix("what version of ")
        .and_then(|s| s.strip_suffix(" do i have"))
        .or_else(|| {
            request
                .strip_prefix("show the ")
                .or_else(|| request.strip_prefix("show "))
                .unwrap_or(request)
                .strip_suffix(" version")
        })?;
    version_command(tool)
}

pub(super) fn version_command(tool: &str) -> Option<&'static str> {
    match tool {
        "rust" | "rust c" | "rustc" => Some("rustc --version"),
        "git" => Some("git --version"),
        "cargo" => Some("cargo --version"),
        "python" | "python three" | "python 3" => Some(if cfg!(windows) {
            "python --version"
        } else {
            "python3 --version"
        }),
        "node" | "node js" | "node.js" => Some("node --version"),
        "go" | "golang" => Some("go version"),
        "deno" => Some("deno --version"),
        "bun" => Some("bun --version"),
        "dot net" | ".net" => Some("dotnet --version"),
        "uv" | "u v" => Some("uv --version"),
        _ => None,
    }
}

fn latest(output: &str) -> String {
    let mut selected = last_lines(output, 5);
    selected.reverse();
    format!("Latest first.\n{}", selected.join("\n"))
}

fn last_lines(output: &str, limit: usize) -> Vec<String> {
    let mut lines: Vec<String> = output
        .lines()
        .rev()
        .map(str::trim_end)
        .filter(|s| !s.is_empty())
        .take(limit)
        .map(|line| clip(line, 250))
        .collect();
    lines.reverse();
    lines
}

fn display_lines(m: &tools::Monitor) -> Vec<String> {
    let text = m.current();
    if m.frame().is_some() {
        let lines: Vec<_> = text.lines().collect();
        if let Some(i) = lines
            .iter()
            .position(|s| s.starts_with("▸ "))
            .or_else(|| lines.iter().position(|s| s.starts_with("› ")))
        {
            let first = i.saturating_sub(2).min(lines.len().saturating_sub(5));
            return lines[first..]
                .iter()
                .take(5)
                .map(|s| clip(s, 250))
                .collect();
        }
    }
    last_lines(&text, 5)
}

impl Harness {
    pub(super) fn watched(&self, job: &Job) -> Result<Reply> {
        let monitor = self
            .monitors
            .get(&job.id)
            .ok_or("That process is no longer running.")?;
        let terminal = job.terminal.ok_or("That task has no terminal.")?;
        let seconds = monitor.started.elapsed().as_secs();
        let mut reply = Reply::new(
            Card::Terminal,
            format!("Task {} running in terminal {terminal}.", job.id),
        );
        if seconds > 0 {
            reply.spoken = format!("Task {} has been running for {seconds} seconds.", job.id);
        }
        reply.view = View::Process {
            task: job.id,
            console: monitor.frame().is_some(),
            accepts_input: monitor.accepts_input() && monitor.frame().is_none_or(|f| !f.protected),
            terminal,
            seconds,
            program: job.goal.clone(),
            folder: if job.cwd.as_os_str().is_empty() {
                "Workspace".to_owned()
            } else {
                format!("Workspace/{}", job.cwd.display())
            },
            lines: display_lines(monitor),
        };
        Ok(reply)
    }

    pub(crate) fn refresh_process(&self, reply: &mut Reply) -> bool {
        let View::Process {
            task,
            seconds,
            accepts_input,
            console,
            lines,
            ..
        } = &mut reply.view
        else {
            return false;
        };
        let Some(m) = self.monitors.get(task) else {
            return false;
        };
        *seconds = m.started.elapsed().as_secs();
        *console = m.frame().is_some();
        *accepts_input = m.accepts_input() && m.frame().is_none_or(|f| !f.protected);
        *lines = display_lines(m);
        true
    }

    pub(super) fn active_terminal_job(&self, terminal: u64) -> Result<Option<&Job>> {
        let mut active = self.profile().jobs.iter().rev().filter(|j| {
            j.terminal == Some(terminal)
                && j.status == Status::Running
                && self.monitors.contains_key(&j.id)
        });
        let first = active.next();
        if active.next().is_some() {
            return Err("Several commands are running in that terminal. Say show tasks, then watch task or stop task with its number.".into());
        }
        Ok(first)
    }

    pub(super) fn running_output(&self, job: &Job, tail: bool) -> Result<Reply> {
        let m = self
            .monitors
            .get(&job.id)
            .ok_or("That task has no live output.")?;
        let mut report = m.current();
        if report.trim().is_empty() {
            report = "No output yet.".into()
        } else if tail {
            report = latest(&report)
        }
        Ok(Reply::new(
            Card::Terminal,
            format!("Task {} running.\n{report}", job.id),
        ))
    }

    pub(super) fn process_command(&mut self, line: &str) -> Result<Option<Reply>> {
        let line = commands::polite(line);
        if let Some(n) = suffix(line, &["watch task ", "watch process "]) {
            let id = number(n).ok_or("Say the running task number.")?;
            let job = self.select(Some(id), false)?;
            return self.watched(job).map(Some);
        }
        let (action, which) = if matches!(
            line,
            "watch the terminal"
                | "watch terminal"
                | "show terminal"
                | "show the terminal"
                | "terminal status"
                | "whats running in the terminal"
                | "whats happening in the terminal"
        ) {
            ("watch", None)
        } else if matches!(
            line,
            "stop terminal"
                | "stop the terminal"
                | "stop the command"
                | "stop command"
                | "cancel command"
                | "cancel the command"
                | "stop the process"
        ) {
            ("stop", None)
        } else if matches!(
            line,
            "read the output"
                | "read output"
                | "show output"
                | "terminal output"
                | "read live output"
                | "read the live output"
                | "show live output"
                | "read the terminal output"
        ) {
            ("output", None)
        } else if matches!(
            line,
            "read the latest output"
                | "read latest output"
                | "read the last few lines"
                | "read the last lines"
        ) {
            ("tail", None)
        } else if let Some(n) = suffix(
            line,
            &[
                "watch terminal ",
                "show terminal ",
                "whats happening in terminal ",
                "whats running in terminal ",
            ],
        ) {
            ("watch", Some(n))
        } else if let Some(n) = suffix(line, &["stop terminal ", "cancel terminal "]) {
            ("stop", Some(n))
        } else if let Some(n) = suffix(
            line,
            &[
                "read terminal ",
                "read output from terminal ",
                "read the output from terminal ",
            ],
        ) {
            ("output", Some(n.trim_end_matches(" output")))
        } else {
            return Ok(None);
        };
        let id = if let Some(n) = which {
            number(n.trim_start_matches("number ")).ok_or("Say the terminal number.")?
        } else {
            self.profile()
                .current
                .ok_or("No terminal is open. Say open a terminal.")?
        };
        let t = self
            .profile()
            .terminals
            .get(&id)
            .ok_or("That terminal is not open.")?;
        if let Some(j) = self.active_terminal_job(id)? {
            return match action {
                "watch" => self.watched(j).map(Some),
                "stop" => {
                    let job = j.id;
                    self.cancel(job, false)?;
                    self.bump_speech();
                    Ok(Some(Reply::new(
                        Card::Terminal,
                        format!(
                            "Stop requested for task {job} in terminal {id}. Check for changes."
                        ),
                    )))
                }
                _ => self.running_output(j, action == "tail").map(Some),
            };
        }
        let text = match action {
            "watch" | "stop" => format!("Terminal {id} is idle. Say read terminal {id} output."),
            _ if t.last.is_empty() => "No output yet.".to_owned(),
            "tail" => latest(&t.last),
            _ => t.last.clone(),
        };
        Ok(Some(Reply::new(Card::Terminal, text)))
    }
}
